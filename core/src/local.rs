//! Local runnerd connect-only client (pseudo-host "local").
//!
//! Talks to the already-running official Runner daemon over its
//! named pipe (Windows) / unix socket, exactly like the official
//! CLI: HELLO {exe_sha256:"", client:"runner-qt"} — never "app",
//! so we cannot block the official app's update takeover. The core
//! never sends SHUTDOWN/takeover and never calls remote_*
//! management ops; exit is disconnect only. Daemon lifecycle
//! (probe/start/restart, boss 2026-12-31) lives in the Qt layer
//! (app/runnerd.cpp), not here.
//!
//! Daemon state is synthesized into the event shapes the Qt
//! side consumes (overview / status / snapshot / output /
//! resized / closed / result / error), so the local node is a
//! first-class node with no UI fork.
//!
//! Delegate-only (boss 2026-12-29): remote nodes are served
//! over this same pipe via the local runnerd's own remote
//! client, using ONLY the allowlisted remote_* ops below
//! (status/computers/overview/follow/request/pair-with-PIN).
//! RunnerQt has no hub identity of its own; no enroll/logout/
//! reset/revoke/pair-open/set-pin/forget/route management:
//! that stays in the official Runner. Remote attach/input/resize use
//! the daemon's remote terminal address (remote:<computer>:
//! <session>) with a RemoteTerminal config on ATTACH, exactly
//! like the official app; take_control rides the attach config,
//! so no remote_take_control/claim op is needed.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub mod term;
pub const LOCAL_HOST: &str = "local";

// Wire frame kinds (runner-core protocol::wire).
const HELLO: u8 = 1;
const WELCOME: u8 = 2;
const MISMATCH: u8 = 3;
// 4 = SHUTDOWN: never sent by us.
const REQUEST: u8 = 5;
const RESPONSE: u8 = 6;
const EVENT: u8 = 7;
const ATTACH: u8 = 8;
const SNAPSHOT: u8 = 9;
const OUTPUT: u8 = 10;
const RESIZED: u8 = 11;
const RESYNC: u8 = 12;
const INPUT: u8 = 13;
const RESIZE: u8 = 14;
const TERMINAL_CLOSED: u8 = 15;
const ATTACH_ERROR: u8 = 16;
const DETACH: u8 = 17;
const SNAPSHOT_DATA: u8 = 18;
const REQUEST_ERROR: u8 = 19;
const SNAPSHOT_ERROR: u8 = 21;
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// Memory guard (60G local-load incident): accumulated
/// snapshot/output chunks are capped; a stream that never
/// sends `last` must not grow a buffer without limit.
const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const TERMINAL_CHUNK: usize = 64 * 1024;

/// The only remote_* daemon ops delegate access may call.
/// Everything else (enroll/logout/reset/revoke/pair-open/
/// pair-link/set-pin/forget/set-computer-*/take-control/...)
/// is account/trust/route management and stays in the
/// official Runner.
pub const DELEGATE_ALLOWED_REMOTE_OPS: &[&str] = &[
    "remote_status",
    "remote_computers",
    "remote_overview",
    "remote_follow",
    "remote_request",
    "remote_pair",
];

/// Guard used by Session::request: non-remote ops pass (local
/// node), remote_* only when allowlisted. This is the single
/// choke point every daemon request goes through.
pub fn delegate_request_allowed(name: &str) -> bool {
    !name.starts_with("remote_")
        || DELEGATE_ALLOWED_REMOTE_OPS.contains(&name)
}

/// Normalize a daemon TerminalController ({kind:desktop|browser|
/// none, name?}) to the shape Qt consumes
/// ({kind:you|desktop|browser|none, name?}): on the local pipe
/// "desktop" is us (the local desktop control group; delegate
/// remote maps You->Desktop and host-desktop/other
/// devices->Browser{name}), so desktop means we hold the size.
pub fn normalize_controller(v: &Value) -> Value {
    match v["kind"].as_str().unwrap_or("") {
        "desktop" => json!({"kind": "you"}),
        "browser" => json!({"kind": "browser",
            "name": v["name"].as_str().unwrap_or("其他设备")}),
        "none" => json!({"kind": "none"}),
        _ => Value::Null,
    }
}

/// Local attach parity with delegate remote attach
/// (`take_control:true`): opening/switching back to a
/// local session must reclaim the desktop control group.
/// A plain local RESIZE does not: upstream ResizeControl::Desktop
/// only applies when the controller already is Desktop, and
/// desktop_input rejects every byte (including automatic DA /
/// focus replies generated while the snapshot loads) with
/// "terminal is controlled elsewhere" when a browser device or
/// nobody holds control. The snapshot header is the first place
/// the controller is known, and it reaches this thread before
/// the snapshot is emitted to Qt, so terminal_take_back written
/// here is ordered on the pipe ahead of any input Qt generates
/// from that snapshot. Unknown/absent controller (old daemon)
/// does not steal; delegate hosts already take via attach config.
pub fn local_snapshot_needs_take_back(host: &str,
                                      controller: &Value) -> bool {
    host == LOCAL_HOST
        && matches!(controller["kind"].as_str(),
                    Some("browser") | Some("none"))
}

/// session/input-error payload session_id: plain locally,
/// `remote:<computer>:<session>` for delegate sessions
/// (upstream remote::terminal_address). Map back to the
/// (host, session) Qt panes are keyed by.
pub fn input_error_target(session_id: &str) -> (String, String) {
    if let Some(rest) = session_id.strip_prefix("remote:") {
        if let Some((computer, session)) = rest.split_once(':') {
            if !computer.is_empty() && !session.is_empty() {
                return (computer.to_string(), session.to_string());
            }
        }
    }
    (LOCAL_HOST.to_string(), session_id.to_string())
}

pub fn remote_address(host: &str, session: &str) -> String {
    format!("remote:{host}:{session}")
}

/// attach_by_session / input-coalescer key: host + session.
fn attach_key(host: &str, session: &str) -> String {
    format!("{host}\u{1f}{session}")
}
fn split_key(key: &str) -> (&str, &str) {
    key.split_once('\u{1f}').unwrap_or((LOCAL_HOST, key))
}

/// ATTACH payload: numbered frame body after the id --
/// session_payload(address) plus, for remote hosts, the
/// RemoteTerminal JSON config (snake_case fields, upstream
/// remote::RemoteTerminal; take_control=true replaces any
/// remote_take_control/claim call).
pub fn attach_payload(host: &str, session: &str,
                      cols: u64, rows: u64) -> io::Result<Vec<u8>> {
    if host == LOCAL_HOST {
        return session_payload(session);
    }
    let mut payload = session_payload(&remote_address(host, session))?;
    let config = json!({
        "computer": host, "session": session,
        "cols": cols, "rows": rows,
        "cell_width": 9, "cell_height": 18,
        "take_control": true,
    });
    payload.extend_from_slice(&serde_json::to_vec(&config)
        .unwrap_or_default());
    Ok(payload)
}

/// Nodes event from the delegate directory. `status` is RemoteStatus
/// (snake_case: account.username, fingerprint, host_id,
/// state.kind, last_error); `computers` is Vec<Computer>
/// (camelCase, id=fingerprint, self/paired/online/activeRoute).
/// The self computer stays in hosts with self=true so Qt hides
/// it as a remote node (本机 is the local pseudo-host).
pub fn delegate_nodes_event(status: &Value, computers: &Value,
                            local_enabled: bool) -> Value {
    let hosts = computers.as_array().cloned().unwrap_or_default();
    let paired: Vec<Value> = hosts.iter()
        .filter(|h| h["paired"].as_bool() == Some(true))
        .filter_map(|h| h["id"].as_str().map(|id| json!(id)))
        .collect();
    let self_id = hosts.iter()
        .find(|h| h["self"].as_bool() == Some(true))
        .and_then(|h| h["id"].as_str())
        .or_else(|| status["fingerprint"].as_str())
        .or_else(|| status["host_id"].as_str())
        .unwrap_or("");
    json!({"event":"nodes","hosts":hosts,"selfId":self_id,
           "paired":paired,"localEnabled":local_enabled,
           "username":status["account"]["username"],
           "displayName":status["account"]["display_name"],
           "origin":status["origin"],
           "hostName":status["host_name"],
           "remoteState":status["state"]["kind"],
           "remoteError":status["last_error"]})
}

/// User-facing text for a delegate directory failure, or
/// None to stay silent. remote_computers timing out after
/// 45000 ms (boss 2026-12-31) is the daemon's server-side
/// request deadline (upstream REMOTE_REQUEST_TIMEOUT=45s):
/// computers() holds the directory lock across the hub list
/// HTTP call, so a hung hub query blocks every directory
/// request behind it. With a cached list we keep showing it
/// silently; without one, say what happened in Chinese
/// instead of the raw protocol message.
pub fn delegate_nodes_error(message: &str,
                            has_cached: bool) -> Option<String> {
    if message.contains("timed out") {
        if has_cached { return None; }
        return Some("远程节点列表请求超时：本地 Runner 向 hub 查询超过 45 秒。\
                     请检查官方 Runner 登录与网络，稍后打开面板重试；本机不受影响"
            .to_string());
    }
    Some(message.to_string())
}

/// One-line discriminator for "remote nodes vanished" reports
/// (boss 2026-12-31): daemon remote state + directory counts,
/// no node names/ids. state=off/stopped/paused or an error
/// means the daemon/hub side lost the directory; state=
/// connected with hosts=1 means the hub list itself returned
/// self-only. Neither is something qt writes: startup only
/// reads remote_status/remote_computers and follows paired
/// online hosts (allowlist has no logout/pause/forget).
pub fn delegate_nodes_diag(status: &Value, computers: &Value) -> String {
    let hosts = computers.as_array().cloned().unwrap_or_default();
    let count = |key: &str| hosts.iter()
        .filter(|h| h[key].as_bool() == Some(true)).count();
    format!(
        "delegate nodes state={} error={} hosts={} self={} paired={} online={}",
        status["state"]["kind"].as_str().unwrap_or("?"),
        status["last_error"].as_str().unwrap_or("-"),
        hosts.len(), count("self"), count("paired"),
        count("online"))
}

pub enum LocalCmd {
    /// One Qt command object (same shape as rq_command input).
    Cmd(Value),
    /// Raw terminal input (fast path): host + session + bytes,
    /// written as daemon INPUT frames, no JSON/base64 between.
    Input(String, String, Vec<u8>),
    SetEnabled(bool),
    /// Own-daemon backend gate (P3): while suppressed this
    /// thread serves delegate remote only -- no 本机
    /// overview/hostState/local commands, which the own
    /// client (own_client.rs) owns. Delegate self-pruning
    /// still keys off local_enabled: 本机 is shown (via the
    /// own daemon), so self must not also follow as a
    /// delegate duplicate.
    SetSuppressed(bool),
    /// Remote backend gate (P2): while suppressed, delegate
    /// remote directory/connect/overview/pushes are off;
    /// own companion client owns remote hosts.
    SetRemoteSuppressed(bool),
    /// One daemon frame from the reader thread, tagged with the
    /// connection generation so frames from a dead connection
    /// never leak into the next one. Sharing the command channel
    /// means one blocking wait wakes on input AND output (the
    /// old loop drained commands only every 250 ms).
    Frame(u64, io::Result<Frame>),
}

// ---- frame codec (pure, unit-tested) ----

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn json(kind: u8, value: &Value) -> Frame {
        Frame { kind, payload: serde_json::to_vec(value).unwrap_or_default() }
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let len = self.payload.len() + 1;
        if len > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        }
        let mut bytes = Vec::with_capacity(len + 4);
        bytes.extend_from_slice(&(len as u32).to_le_bytes());
        bytes.push(self.kind);
        bytes.extend_from_slice(&self.payload);
        Ok(bytes)
    }
    pub fn read(reader: &mut impl Read) -> io::Result<Frame> {
        let mut header = [0u8; 4];
        reader.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header) as usize;
        if !(1..=MAX_FRAME).contains(&len) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame length"));
        }
        let mut bytes = vec![0u8; len];
        reader.read_exact(&mut bytes)?;
        Ok(Frame { kind: bytes[0], payload: bytes[1..].to_vec() })
    }
    pub fn decode_json(&self) -> Option<Value> {
        serde_json::from_slice(&self.payload).ok()
    }
}

pub fn numbered(kind: u8, id: u64) -> Frame {
    Frame { kind, payload: id.to_le_bytes().to_vec() }
}

pub fn session_payload(id: &str) -> io::Result<Vec<u8>> {
    let len = u16::try_from(id.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "session id too long"))?;
    let mut payload = len.to_le_bytes().to_vec();
    payload.extend_from_slice(id.as_bytes());
    Ok(payload)
}

struct Binary<'a>(&'a [u8]);
impl<'a> Binary<'a> {
    fn take(&mut self, count: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short terminal frame"));
        }
        let (head, tail) = self.0.split_at(count);
        self.0 = tail;
        Ok(head)
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
}

// ---- overview synthesis (pure, unit-tested) ----

/// Background-work evidence from AgentObservation:
/// (active OSC 7501 child records, ended-turn-with-background
/// flag). Official Runner surfaces these as detail text only
/// and never lifts root status (upstream #1556: pi main idle
/// while a subagent runs). qt lifts idle -> working on either
/// signal; whether pi emits child records is what the
/// diagnostic log (bg_diag_lines) verifies on boss's machine.
pub fn background_work(agent: &Value) -> (u64, bool) {
    let obs = &agent["observation"];
    (
        obs["program_status"]["background_tasks"]
            .as_u64().unwrap_or(0),
        obs["background"].as_bool().unwrap_or(false),
    )
}

/// Diagnostic lines for background-work transitions: one line
/// per session whose (lifecycle, activity, background_tasks,
/// background) signature changed since `seen`, including the
/// first observation. The zero case must log too: boss's
/// 2027-01-01 repro produced no line at all because a session
/// already idle with background_tasks=0 at first sight was
/// recorded in `seen` silently and, the signature never
/// changing while the subagent ran, never logged -- exactly
/// the evidence (pi emits no child records) the diagnostic
/// exists to capture. Pure; caller writes to local-attach.log.
pub fn bg_diag_lines(
    statuses: &Value,
    seen: &mut std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(map) = statuses.as_object() else { return lines };
    for (id, agent) in map {
        let (tasks, background) = background_work(agent);
        let activity = agent["observation"]["activity"]
            .as_str().unwrap_or("");
        let lifecycle = agent["lifecycle"].as_str().unwrap_or("");
        let sig = format!("{lifecycle}/{activity}/{tasks}/{background}");
        if seen.get(id) == Some(&sig) { continue; }
        seen.insert(id.clone(), sig);
        lines.push(format!(
            "bg-status session={id} lifecycle={lifecycle} \
             activity={activity} background_tasks={tasks} \
             background={background}"));
    }
    lines
}


/// qt-side workaround for upstream #1556 (boss 2027-01-01):
/// pi-subagents emits OSC 7501 child records
/// (app=pi-subagents, id=subagents/<run>) but runnerd's pi
/// runtime only counts child records whose app matches the
/// root app=pi, so background_tasks stays 0. The daemon does
/// forward raw PTY output to attached subscribers, so qt can
/// scan the output stream of an OPEN pane itself and lift
/// idle -> working while a child record is active. Limits:
/// only attached panes produce output (unopened sessions are
/// invisible), and records emitted before attach are not in
/// the snapshot, so a subagent already running when the tab
/// opens is missed until its next state change. Pure scanner;
/// `tail` carries a split sequence across output chunks.
/// Returns true when the active set changed.
pub fn scan_subagent_osc(
    data: &[u8],
    tail: &mut Vec<u8>,
    active: &mut HashSet<String>,
) -> bool {
    let mut buf = std::mem::take(tail);
    buf.extend_from_slice(data);
    let mut changed = false;
    let mut i = 0;
    while i + 7 <= buf.len() {
        if &buf[i..i + 7] != b"\x1b]7501;" {
            i += 1;
            continue;
        }
        // Find terminator: BEL or ST (ESC \).
        let start = i + 7;
        let mut end = None;
        let mut j = start;
        while j < buf.len() && j - start <= 512 {
            if buf[j] == 0x07 {
                end = Some((j, j + 1));
                break;
            }
            if buf[j] == 0x1b && j + 1 < buf.len() && buf[j + 1] == b'\\' {
                end = Some((j, j + 2));
                break;
            }
            j += 1;
        }
        let Some((body_end, next)) = end else {
            // Incomplete sequence: keep from ESC as tail
            // (capped; an over-long body is dropped).
            if buf.len() - i <= 512 {
                *tail = buf[i..].to_vec();
            }
            return changed;
        };
        let body = String::from_utf8_lossy(&buf[start..body_end]);
        let mut app = "";
        let mut id = "";
        let mut state = "";
        for field in body.split(':') {
            if let Some((k, v)) = field.split_once('=') {
                match k {
                    "app" => app = v,
                    "id" => id = v,
                    "state" => state = v,
                    _ => {}
                }
            }
        }
        if app == "pi-subagents" && id.starts_with("subagents/") {
            changed |= match state {
                "working" | "blocked" => active.insert(id.to_string()),
                _ => active.remove(id),
            };
        }
        i = next;
    }
    // Keep a possible split prefix of the marker as tail.
    let keep = (0..7.min(buf.len()))
        .rev()
        .find(|&n| n == 0 || buf.ends_with(&b"\x1b]7501;"[..n]))
        .unwrap_or(0);
    if keep > 0 {
        *tail = buf[buf.len() - keep..].to_vec();
    }
    changed
}

/// Map daemon AgentStatus JSON to the Qt status vocabulary
/// (needsYou / working / starting / idle / stopped / error).
pub fn map_status(agent: Option<&Value>, entry_status: &str) -> (String, bool, i64) {
    let Some(agent) = agent else {
        return match entry_status {
            "stopped" | "crashed" => ("stopped".into(), false, 0),
            _ => ("idle".into(), false, 0),
        };
    };
    let unread_since = agent["unread_since"].as_i64().unwrap_or(0);
    let unread = unread_since != 0;
    let lifecycle = agent["lifecycle"].as_str().unwrap_or("");
    let status = match lifecycle {
        "stopped" => "stopped",
        "error" => "error",
        "starting" | "resuming" => "starting",
        _ => {
            let interactions = agent["observation"]["interactions"]
                .as_array().map(|a| !a.is_empty()).unwrap_or(false);
            let (bg_tasks, background) = background_work(agent);
            if interactions {
                "needsYou"
            } else if agent["observation"]["activity"].as_str() == Some("working")
                || bg_tasks > 0 || background {
                // #1556: main idle while subagent/background
                // work runs still counts as working in qt.
                "working"
            } else {
                "idle"
            }
        }
    };
    (status.into(), unread, unread_since)
}

fn entry_title(entry: &Value, fallback: &str) -> String {
    entry["title"].as_str()
        .filter(|t| !t.is_empty())
        .or_else(|| entry["live_title"].as_str().filter(|t| !t.is_empty()))
        .or_else(|| entry["display_name"].as_str().filter(|t| !t.is_empty()))
        .unwrap_or(fallback)
        .to_string()
}

/// Local MissionPhase is snake_case; Qt wire is camelCase.
fn map_phase(phase: &str) -> &str {
    match phase {
        "needs_you" => "needsYou",
        other => other, // failed/interrupted/working/settled/ended
    }
}

/// Build a Qt-shaped overview from daemon list responses.
/// `projects`: project_list result; `entries`:
/// session_list_recent_direct result; `statuses`:
/// session_status_snapshot result (map session -> AgentStatus);
/// `mission_snapshots`: mission_status result per mission
/// (MissionStatusSnapshot: mission/phase/crew/sessions/
/// pending_asks); `archived`: session_list_archived result.
/// All tolerant: missing/malformed parts degrade to empty, never
/// fail the whole overview. No terminalPalette: the daemon has
/// no palette getter (terminal_palette is an app->daemon setter),
/// so the UI falls back to its built-in palette for 本机.
pub fn synthesize_overview(
    projects: &Value,
    entries: &Value,
    statuses: &Value,
    mission_snapshots: &[Value],
    archived: &Value,
) -> Value {
    let mut project_rows = Vec::new();
    if let Some(list) = projects.as_array() {
        for p in list {
            project_rows.push(json!({
                "id": p["id"], "name": p["name"], "cwd": p["cwd"],
            }));
        }
    }
    let mut sessions = serde_json::Map::new();
    let mut tabs = Vec::new();
    if let Some(list) = entries.as_array() {
        for entry in list {
            let Some(id) = entry["session_id"].as_str() else { continue };
            if entry["archived_at"].is_string() { continue; }
            let runtime = entry["agent_runtime"].as_str().unwrap_or("");
            let kind = if runtime == "shell" { "shell" } else { "chat" };
            let title = entry_title(entry, id);
            let (status, unread, unread_since) = map_status(
                statuses.get(id),
                entry["status"].as_str().unwrap_or(""),
            );
            sessions.insert(id.to_string(), json!({
                "title": title,
                "status": status,
                "kind": kind,
                "runtime": runtime,
                "cwd": entry["cwd"],
                "unread": unread,
                "unreadSince": unread_since,
                "resumable": entry["resumable"],
                "forkable": entry["forkable"],
            }));
            tabs.push(json!({
                "id": id,
                "name": title,
                "project": entry["project_id"],
                "panes": {"session": id},
                "shells": [],
            }));
        }
    }
    // Missions: member sessions join the sessions map (kind
    // agent/shell) so picker/tabs/notifications treat them like
    // any session; asks ride along for visibility.
    let mut missions = Vec::new();
    for snapshot in mission_snapshots {
        let mission = &snapshot["mission"];
        let Some(mission_id) = mission["id"].as_str() else { continue };
        if mission["archived_at"].is_string() { continue; }
        let mut members = Vec::new();
        let mut shells = Vec::new();
        if let Some(rows) = snapshot["sessions"].as_array() {
            for row in rows {
                let Some(id) = row["id"].as_str() else { continue };
                let runtime = row["runtime"].as_str().unwrap_or("");
                let handle = row["handle"].as_str().unwrap_or("");
                let is_shell = runtime == "shell";
                if is_shell {
                    shells.push(json!(id));
                } else {
                    members.push(json!({
                        "handle": handle, "session": id,
                        "lead": row["lead"].as_bool().unwrap_or(false),
                    }));
                }
                if !sessions.contains_key(id) {
                    let title = row["live_title"].as_str()
                        .filter(|t| !t.is_empty())
                        .unwrap_or(if handle.is_empty() { id } else { handle });
                    let (status, unread, unread_since) = map_status(
                        statuses.get(id),
                        row["status"].as_str().unwrap_or(""),
                    );
                    sessions.insert(id.to_string(), json!({
                        "title": title,
                        "status": status,
                        "kind": if is_shell { "shell" } else { "agent" },
                        "runtime": runtime,
                        "cwd": row["cwd"],
                        "unread": unread,
                "unreadSince": unread_since,
                    }));
                }
            }
        }
        let mut asks = Vec::new();
        if let Some(list) = snapshot["pending_asks"].as_array() {
            for ask in list {
                asks.push(json!({
                    "question": ask["question_id"],
                    "from": ask["asker"],
                    "prompt": ask["prompt"],
                    "choices": ask["choices"],
                }));
            }
        }
        let phase = snapshot["phase"].as_str().map(map_phase);
        missions.push(json!({
            "id": mission_id,
            "project": mission["project_id"],
            "title": mission["title"].as_str().unwrap_or(mission_id),
            "crew": snapshot["crew"]["name"].as_str().unwrap_or(""),
            "state": if mission["status"].as_str() == Some("running") {
                "running"
            } else {
                "stopped"
            },
            "pinned": !mission["pinned_at"].is_null(),
            "members": members,
            "asks": asks,
            "shells": shells,
            "phase": phase,
            "cwd": mission["cwd"],
        }));
    }
    // Archived direct sessions (restore entry point; remote
    // hosts never send this).
    let mut archived_rows = Vec::new();
    if let Some(list) = archived.as_array() {
        for entry in list {
            let Some(id) = entry["session_id"].as_str() else { continue };
            archived_rows.push(json!({
                "session": id,
                "title": entry_title(entry, id),
                "runtime": entry["agent_runtime"],
                "cwd": entry["cwd"],
                "project": entry["project_id"],
            }));
        }
    }
    json!({
        "projects": project_rows,
        "sessions": Value::Object(sessions),
        "tabs": tabs,
        "missions": missions,
        "archived": archived_rows,
    })
}

// ---- transport ----

/// Windows named-pipe client with overlapped I/O (#6). A
/// synchronous pipe handle serializes concurrent read/write
/// in the kernel: the reader thread blocked waiting for the
/// next frame prevented the writer from ever issuing the
/// first REQUEST, so the local node connected but overview/
/// input hung. FILE_FLAG_OVERLAPPED + a per-operation event
/// makes reads and writes genuinely concurrent on cloned
/// handles. Raw FFI, no extra crate (same approach as the
/// WinRT toast code on the Qt side).
#[cfg(windows)]
mod win_pipe {
    use std::ffi::OsStr;
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    type Handle = *mut core::ffi::c_void;
    const INVALID_HANDLE: isize = -1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const ERROR_IO_PENDING: u32 = 997;
    const DUPLICATE_SAME_ACCESS: u32 = 2;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    extern "system" {
        fn CreateFileW(name: *const u16, access: u32, share: u32,
                       security: *mut core::ffi::c_void,
                       disposition: u32, flags: u32,
                       template: Handle) -> Handle;
        fn ReadFile(handle: Handle, buffer: *mut u8, len: u32,
                    read: *mut u32,
                    overlapped: *mut Overlapped) -> i32;
        fn WriteFile(handle: Handle, buffer: *const u8, len: u32,
                     written: *mut u32,
                     overlapped: *mut Overlapped) -> i32;
        fn CreateEventW(security: *mut core::ffi::c_void,
                        manual_reset: i32, initial: i32,
                        name: *const u16) -> Handle;
        fn GetOverlappedResult(handle: Handle,
                               overlapped: *mut Overlapped,
                               transferred: *mut u32,
                               wait: i32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn DuplicateHandle(source_process: Handle, source: Handle,
                           target_process: Handle,
                           target: *mut Handle, access: u32,
                           inherit: i32, options: u32) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetLastError() -> u32;
    }

    pub struct WinPipe {
        handle: Handle,
    }
    // Handles are process-wide; each operation carries its
    // own OVERLAPPED + event, so concurrent read/write from
    // the reader and writer threads is safe.
    unsafe impl Send for WinPipe {}

    impl WinPipe {
        pub fn open(path: &str) -> io::Result<Self> {
            let wide: Vec<u16> = OsStr::new(path)
                .encode_wide().chain(Some(0)).collect();
            let handle = unsafe {
                CreateFileW(wide.as_ptr(),
                            GENERIC_READ | GENERIC_WRITE, 0,
                            ptr::null_mut(), OPEN_EXISTING,
                            FILE_FLAG_OVERLAPPED, ptr::null_mut())
            };
            if handle as isize == INVALID_HANDLE {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            let mut target: Handle = ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(GetCurrentProcess(), self.handle,
                                GetCurrentProcess(), &mut target,
                                0, 0, DUPLICATE_SAME_ACCESS)
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle: target })
        }

        fn overlapped_io(&self, write: bool,
                         buffer: &mut [u8]) -> io::Result<usize> {
            let event = unsafe {
                CreateEventW(ptr::null_mut(), 1, 0, ptr::null())
            };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut overlapped = Overlapped {
                internal: 0, internal_high: 0,
                offset: 0, offset_high: 0, event,
            };
            let mut transferred: u32 = 0;
            let started = unsafe {
                if write {
                    WriteFile(self.handle, buffer.as_ptr(),
                              buffer.len() as u32,
                              &mut transferred, &mut overlapped)
                } else {
                    ReadFile(self.handle, buffer.as_mut_ptr(),
                             buffer.len() as u32,
                             &mut transferred, &mut overlapped)
                }
            };
            let result = if started != 0 {
                Ok(transferred as usize)
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    // Block this thread only; the peer thread's
                    // operation on its cloned handle proceeds.
                    let done = unsafe {
                        GetOverlappedResult(
                            self.handle, &mut overlapped,
                            &mut transferred, 1)
                    };
                    if done != 0 {
                        Ok(transferred as usize)
                    } else {
                        Err(io::Error::last_os_error())
                    }
                } else {
                    Err(io::Error::from_raw_os_error(err as i32))
                }
            };
            unsafe { CloseHandle(event) };
            result
        }
    }

    impl Read for WinPipe {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() { return Ok(0); }
            self.overlapped_io(false, buffer)
        }
    }

    impl Write for WinPipe {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if buffer.is_empty() { return Ok(0); }
            // overlapped_io takes &mut for the read path; the
            // write path never mutates through the pointer.
            let mut copy = buffer.to_vec();
            self.overlapped_io(true, &mut copy)
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    impl Drop for WinPipe {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

#[cfg(windows)]
type Stream = win_pipe::WinPipe;
#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;

fn endpoint() -> String {
    if let Ok(p) = std::env::var("RUNNER_QT_LOCAL_ENDPOINT") {
        if !p.is_empty() { return p; }
    }
    #[cfg(windows)]
    {
        r"\\.\pipe\com.wycstudios.runnerd".to_string()
    }
    #[cfg(unix)]
    {
        let base = std::env::var("XDG_DATA_HOME")
            .unwrap_or_else(|_| format!("{}/.local/share",
                std::env::var("HOME").unwrap_or_else(|_| ".".into())));
        format!("{base}/com.wycstudios.runner/runnerd.sock")
    }
}

fn connect_stream() -> io::Result<Stream> {
    let path = endpoint();
    #[cfg(windows)]
    {
        // Named-pipe client via CreateFile; ERROR_PIPE_BUSY (231)
        // means all instances busy: brief retry like upstream.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match Stream::open(&path) {
                Ok(file) => return Ok(file),
                Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e),
            }
        }
    }
    #[cfg(unix)]
    {
        Stream::connect(&path)
    }
}

fn emit_host_state(state: &str, message: &str) {
    emit_host_state_host(LOCAL_HOST, state, message, "local");
}

fn emit_host_state_host(host: &str, state: &str, message: &str,
                        route: &str) {
    crate::emit(json!({"event":"hostState","host":host,"state":state,
                       "message":message,"route":route,
                       "endpoint":if host == LOCAL_HOST {
                           endpoint()
                       } else { String::new() }}));
}

fn emit_error_host(host: &str, tag: &str, message: &str) {
    emit_error_host_session(host, tag, "", message);
}

fn emit_error_host_session(host: &str, tag: &str, session: &str,
                           message: &str) {
    crate::emit(json!({"event":"error","host":host,"tag":tag,
                       "session":session,
                       "code":if host == LOCAL_HOST { "local" }
                              else { "delegate" },
                       "message":message}));
}

/// Session an action request targets, for exact error
/// attribution in the UI (delegate envelope, local ops).
fn request_session(args: &Value) -> String {
    for path in [&["session_id"][..], &["session"][..],
                 &["request", "session"][..],
                 &["request", "target", "id"][..],
                 &["source_session_id"][..]] {
        let mut cur = args;
        for key in path { cur = &cur[*key]; }
        if let Some(s) = cur.as_str().filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    String::new()
}

/// Capped diagnostic log for local attach failures (boss blank
/// pane): %APPDATA%\syrr\RunnerQt\local-attach.log on Windows.
/// Best-effort; never blocks the protocol path on failure.
pub fn diag(message: &str) {
    let dir = std::env::var("APPDATA")
        .map(|d| format!("{d}\\syrr\\RunnerQt"))
        .unwrap_or_else(|_| format!("{}/.local/share/syrr/RunnerQt",
            std::env::var("HOME").unwrap_or_else(|_| ".".into())));
    let _ = std::fs::create_dir_all(&dir);
    let path = format!("{dir}/local-attach.log");
    if std::fs::metadata(&path).map(|m| m.len() > 128 * 1024)
        .unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true).append(true).open(&path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "{secs} {message}");
    }
}

struct Attach {
    host: String,
    session: String,
    subscriber: u64,
    /// Desired viewport from Qt. The daemon assigns the
    /// subscriber id only with the snapshot, so a resize sent
    /// before that (subscriber 0) can be dropped and the host
    /// keeps its old size -- snapshot/cursor then map onto the
    /// wrong grid (pwsh prompt/cursor split after connect).
    /// Remember it and send RESIZE once the subscriber is known.
    pending_cols: u64,
    pending_rows: u64,
    snapshot_meta: Option<Value>,
    snapshot_buf: Vec<u8>,
    output_buf: Vec<u8>,
    /// Split OSC 7501 sequence tail for scan_subagent_osc.
    osc_tail: Vec<u8>,
}

/// Overview refresh gate (#7): at most one round in flight;
/// triggers during a round coalesce into one pending round.
/// Without this, timer/EVENT/result triggers stacked rounds
/// (5 requests + up to 50 mission_status each) until runnerd
/// rejected requests with "too many pending requests" --
/// including foreground session_resume sharing the connection.
#[derive(Default)]
struct RefreshGate {
    in_flight: bool,
    pending: bool,
}
impl RefreshGate {
    /// True = start a round now; false = coalesced.
    fn request(&mut self) -> bool {
        if self.in_flight {
            self.pending = true;
            false
        } else {
            self.in_flight = true;
            true
        }
    }
    /// Round finished/abandoned. True = run the coalesced round.
    fn finish(&mut self) -> bool {
        self.in_flight = false;
        std::mem::take(&mut self.pending)
    }
}

/// mission_status fan-out cap: daemon concurrency is 8 with a
/// 64-deep queue; leave headroom for foreground ops (resume).
const MISSION_STATUS_CONCURRENCY: usize = 2;
const OVERVIEW_TIMEOUT: Duration = Duration::from_secs(15);

struct Session {
    writer: Arc<Mutex<Stream>>,
    next_id: u64,
    /// request id -> (tag, host, sent-at, session); host is
    /// LOCAL_HOST for local ops, the computer id for delegate.
    pending: HashMap<u64, (String, String, Instant, String)>,
    /// 本机 node served/shown. Delegate remote access is
    /// always on and does not depend on this.
    local_enabled: bool,
    /// Own backend active: 本机 is served by own_client,
    /// not this pipe (see LocalCmd::SetSuppressed).
    local_suppressed: bool,
    remote_suppressed: bool,
    /// Delegate computers we remote_follow (connected hosts).
    followed: HashSet<String>,
    delegate_status: Option<Value>,
    delegate_computers: Option<Value>,
    /// Nodes fetch parts still outstanding (1=status,
    /// 2=computers); nodes event emits when both land.
    delegate_nodes_wait: u8,
    /// A refresh arrived while a directory fetch was in
    /// flight: coalesce into one follow-up fetch instead of
    /// stacking remote_computers requests behind the
    /// daemon directory lock (45s timeout, boss 2026-12-31).
    delegate_nodes_pending: bool,
    attaches: HashMap<u64, Attach>,
    attach_by_session: HashMap<String, u64>,
    latest_projects: Value,
    latest_entries: Value,
    latest_statuses: Value,
    /// Last bg-status diagnostic signature per session
    /// (transition-only logging, #1556 verification).
    bg_diag_seen: HashMap<String, String>,
    /// Active pi-subagents child ids scanned from attached
    /// panes' raw output, per local session (#1556 qt
    /// workaround; cleared on detach/close, see scanner doc).
    scanned_subagents: HashMap<String, HashSet<String>>,
    latest_mission_snapshots: Vec<Value>,
    latest_archived: Value,
    session_kinds: HashMap<String, String>,
    overview_parts: u8, // bitmask of parts received this round
    overview_round: u64,
    mission_queue: VecDeque<String>, // mission_status not yet sent
    mission_in_flight: usize,
    overview_gate: RefreshGate,
    overview_started: Instant,
    last_overview: Instant,
    app_version: String,
}

impl Session {
    fn new(writer: Arc<Mutex<Stream>>, local_enabled: bool,
           local_suppressed: bool, remote_suppressed: bool) -> Self {
        Self {
            writer,
            next_id: 0,
            pending: HashMap::new(),
            local_enabled,
            local_suppressed,
            remote_suppressed,
            followed: HashSet::new(),
            delegate_status: None,
            delegate_computers: None,
            delegate_nodes_wait: 0,
            delegate_nodes_pending: false,
            attaches: HashMap::new(),
            attach_by_session: HashMap::new(),
            latest_projects: json!([]),
            latest_entries: json!([]),
            latest_statuses: json!({}),
            bg_diag_seen: HashMap::new(),
            scanned_subagents: HashMap::new(),
            latest_mission_snapshots: Vec::new(),
            latest_archived: json!([]),
            session_kinds: HashMap::new(),
            overview_parts: 0,
            overview_round: 0,
            mission_queue: VecDeque::new(),
            mission_in_flight: 0,
            overview_gate: RefreshGate::default(),
            overview_started: Instant::now(),
            last_overview: Instant::now() - Duration::from_secs(10),
            app_version: String::new(),
        }
    }

    /// This pipe serves 本机 right now (enabled and not
    /// handed to the own daemon).
    fn local_active(&self) -> bool {
        self.local_enabled && !self.local_suppressed
    }

    fn send(&self, frame: &Frame) -> io::Result<()> {
        let bytes = frame.encode()?;
        let mut writer = self.writer.lock().unwrap();
        writer.write_all(&bytes)?;
        writer.flush()
    }

    fn request(&mut self, name: &str, args: Value, tag: &str) -> io::Result<()> {
        self.request_host(name, args, tag, LOCAL_HOST)
    }

    fn request_host(&mut self, name: &str, args: Value, tag: &str,
                    host: &str) -> io::Result<()> {
        // Delegate allowlist guard (single choke point).
        if name.starts_with("remote_")
            && !delegate_request_allowed(name) {
            diag(&format!("blocked remote op {name}"));
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                                      "remote op not allowlisted"));
        }
        self.next_id += 1;
        let id = self.next_id;
        // Request enum is externally tagged: {"session_list_recent_direct":{}}
        let session = request_session(&args);
        let mut request = serde_json::Map::new();
        request.insert(name.to_string(), args);
        let call = json!({"id": id, "request": Value::Object(request)});
        self.pending.insert(id, (tag.to_string(), host.to_string(),
                                 Instant::now(), session));
        if let Err(err) = self.send(&Frame::json(REQUEST, &call)) {
            self.pending.remove(&id);
            return Err(err);
        }
        Ok(())
    }

    // ---- delegate (scheme A) ----

    /// Fetch remote_status + remote_computers; the nodes event
    /// emits when both replies land (either may error first).
    fn request_delegate_nodes(&mut self) {
        if self.remote_suppressed { return; }
        if self.delegate_nodes_wait != 0 {
            self.delegate_nodes_pending = true;
            return;
        }
        self.delegate_nodes_wait = 0b11;
        let _ = self.request_host("remote_status", json!({}),
                                  "delegate:status", "");
        let _ = self.request_host("remote_computers", json!({}),
                                  "delegate:computers", "");
    }

    /// Computers only (remote/status event already gave status).
    fn request_delegate_computers(&mut self) {
        if self.remote_suppressed { return; }
        if self.delegate_nodes_wait & 0b10 != 0 {
            self.delegate_nodes_pending = true;
            return;
        }
        self.delegate_nodes_wait |= 0b10;
        let _ = self.request_host("remote_computers", json!({}),
                                  "delegate:computers", "");
    }

    fn delegate_nodes_part_done(&mut self, bit: u8) {
        self.delegate_nodes_wait &= !bit;
        if self.delegate_nodes_wait == 0 {
            if self.local_enabled {
                if let Some(self_id) = self.delegate_self_id() {
                    self.followed.remove(&self_id);
                }
            }
            if !self.remote_suppressed {
              if let Some(computers) = &self.delegate_computers {
                let status = self.delegate_status.clone()
                    .unwrap_or_else(|| json!({}));
                let local = crate::with_state(|st| st.local_enabled);
                diag(&delegate_nodes_diag(&status, computers));
                crate::emit(delegate_nodes_event(
                    &status, computers, local));
              }
            }
            if self.delegate_nodes_pending {
                self.delegate_nodes_pending = false;
                self.request_delegate_nodes();
            }
        }
    }

    fn delegate_self_id(&self) -> Option<String> {
        self.delegate_computers.as_ref()
            .and_then(|c| c.as_array())
            .and_then(|list| list.iter().find(|h| {
                h["self"].as_bool() == Some(true)
            }))
            .and_then(|h| h["id"].as_str().map(str::to_string))
            .or_else(|| self.delegate_status.as_ref()
                .and_then(|st| st["fingerprint"].as_str()
                    .or_else(|| st["host_id"].as_str()))
                .map(str::to_string))
    }

    /// connect: follow for overview pushes + one overview fetch.
    fn delegate_connect(&mut self, host: &str) {
        if self.remote_suppressed { return; }
        // Self while 本机 is on is the local node, never a
        // second delegate overview/notification source. A
        // follow started before self was known (or while
        // 本机 was off) is pruned when computers land.
        if self.local_enabled
            && self.delegate_self_id().as_deref() == Some(host) {
            self.followed.remove(host);
            return;
        }
        // Qt sends connect on every nodes refresh; follow once
        // per connection (pushes keep the overview fresh).
        if !self.followed.insert(host.to_string()) {
            return;
        }
        emit_host_state_host(host, "connecting", "委托连接中…",
                             "delegate");
        if self.request_host(
            "remote_follow",
            json!({"computer": host, "follow": true}),
            "delegate:follow", host).is_err() {
            self.followed.remove(host);
        }
        self.delegate_overview(host);
    }

    fn delegate_overview(&mut self, host: &str) {
        if self.remote_suppressed { return; }
        let _ = self.request_host(
            "remote_overview", json!({"computer": host}),
            "delegate:overview", host);
    }

    fn delegate_route(&self, host: &str) -> String {
        self.delegate_computers.as_ref()
            .and_then(|c| c.as_array())
            .and_then(|list| list.iter()
                .find(|h| h["id"].as_str() == Some(host)))
            .and_then(|h| h["activeRoute"].as_str())
            .unwrap_or("delegate")
            .to_string()
    }

    // One overview round: projects + direct entries + statuses +
    // mission list + archived list, then one mission_status per
    // live mission (members + pending asks). Local pipe only;
    // tags carry the round so a slow reply from a superseded
    // round can never corrupt the current one.
    fn request_overview(&mut self) {
        // 本机 toggled off: no local overview, hence no local
        // notifications either. Delegate remote overviews are
        // separate (remote_overview / remote/overview pushes).
        if !self.local_active() { return; }
        if !self.overview_gate.request() {
            return; // coalesced into one pending round (#7)
        }
        self.overview_started = Instant::now();
        self.overview_round += 1;
        let round = self.overview_round;
        self.overview_parts = 0;
        self.mission_queue.clear();
        self.mission_in_flight = 0;
        self.latest_mission_snapshots.clear();
        let tag = |part: &str| format!("overview:{round}:{part}");
        let _ = self.request("project_list", json!({}), &tag("projects"));
        let _ = self.request("session_list_recent_direct", json!({}), &tag("entries"));
        let _ = self.request("session_status_snapshot", json!({}), &tag("statuses"));
        let _ = self.request("mission_list", json!({"crew_id": Value::Null}),
                             &tag("missions"));
        let _ = self.request("session_list_archived", json!({}), &tag("archived"));
        self.last_overview = Instant::now();
    }

    fn maybe_emit_overview(&mut self) {
        if self.overview_parts == 0b11111
            && self.mission_queue.is_empty()
            && self.mission_in_flight == 0 {
            self.overview_parts = 0;
            // #1556 qt workaround: scanned pi-subagents
            // children count as background_tasks (runnerd
            // filters them out by app, see scan_subagent_osc).
            let mut statuses = self.latest_statuses.clone();
            for (session, ids) in &self.scanned_subagents {
                if ids.is_empty() { continue; }
                if let Some(agent) = statuses.get_mut(session) {
                    let cur = background_work(agent).0;
                    agent["observation"]["program_status"]
                        ["background_tasks"] =
                        json!(cur.max(ids.len() as u64));
                }
            }
            let overview = synthesize_overview(
                &self.latest_projects, &self.latest_entries,
                &statuses, &self.latest_mission_snapshots,
                &self.latest_archived);
            crate::emit(json!({"event":"overview","host":LOCAL_HOST,"overview":overview}));
            if self.overview_gate.finish() {
                self.request_overview();
            }
        }
    }

    /// Send queued mission_status up to the concurrency cap.
    fn pump_missions(&mut self) {
        while self.mission_in_flight < MISSION_STATUS_CONCURRENCY {
            let Some(id) = self.mission_queue.pop_front() else { break };
            self.mission_in_flight += 1;
            let round = self.overview_round;
            let _ = self.request(
                "mission_status",
                json!({"id": id}),
                &format!("overview:{round}:mission:{id}"));
        }
    }

    fn mission_done(&mut self) {
        self.mission_in_flight =
            self.mission_in_flight.saturating_sub(1);
        self.pump_missions();
        self.maybe_emit_overview();
    }

    /// A round whose replies never arrive (daemon queue stuck)
    /// must not wedge refresh forever: abandon it after the
    /// timeout, drop its pending tags, and run the coalesced
    /// round if any. Foreground requests are untouched and
    /// never auto-retried (#7).
    fn check_overview_timeout(&mut self) {
        if !self.overview_gate.in_flight
            || self.overview_started.elapsed() <= OVERVIEW_TIMEOUT {
            return;
        }
        let round = self.overview_round;
        let dropped = self.pending.values()
            .filter(|(tag, _, _, _)| tag.starts_with("overview:"))
            .count();
        diag(&format!(
            "overview round {round} timed out after {:?}:              dropping {dropped} pending, {} total in flight",
            self.overview_started.elapsed(), self.pending.len()));
        self.pending.retain(|_, (tag, _, _, _)| {
            !tag.starts_with("overview:")
        });
        self.overview_parts = 0;
        self.mission_queue.clear();
        self.mission_in_flight = 0;
        if self.overview_gate.finish() {
            self.request_overview();
        }
    }

    /// Parse "overview:{round}:{part}" -> part, current round only.
    fn overview_part<'a>(&self, tag: &'a str) -> Option<&'a str> {
        let rest = tag.strip_prefix("overview:")?;
        let (round, part) = rest.split_once(':')?;
        if round.parse::<u64>().ok()? != self.overview_round {
            return None;
        }
        Some(part)
    }

    fn overview_part_done(&mut self, part: &str) {
        self.overview_parts |= match part {
            "projects" => 0b00001,
            "entries" => 0b00010,
            "statuses" => 0b00100,
            "missions" => 0b01000,
            "archived" => 0b10000,
            _ => 0,
        };
        self.maybe_emit_overview();
    }

    fn attach(&mut self, host: &str, session: &str,
              cols: u64, rows: u64) {
        let key = attach_key(host, session);
        if self.attach_by_session.contains_key(&key) {
            // Re-attach: drop the old subscription first.
            self.detach(host, session);
        }
        self.next_id += 1;
        let id = self.next_id;
        let Ok(mut payload) = attach_payload(host, session, cols, rows)
            else { return };
        let mut frame = numbered(ATTACH, id);
        frame.payload.append(&mut payload);
        self.attaches.insert(id, Attach {
            host: host.to_string(),
            session: session.to_string(),
            subscriber: 0,
            pending_cols: cols,
            pending_rows: rows,
            snapshot_meta: None,
            snapshot_buf: Vec::new(),
            output_buf: Vec::new(),
            osc_tail: Vec::new(),
        });
        self.attach_by_session.insert(key.clone(), id);
        diag(&format!("attach host={host} session={session} id={id} cols={cols} rows={rows}"));
        if self.send(&frame).is_err() {
            diag(&format!("attach send failed host={host} session={session}"));
            self.attaches.remove(&id);
            self.attach_by_session.remove(&key);
        }
    }

    /// RESIZE frame; session_id is the plain session locally,
    /// the remote:<computer>:<session> address for delegate.
    fn send_resize(&self, host: &str, session: &str,
                   subscriber: u64, cols: u64, rows: u64) {
        if subscriber == 0 { return; }
        let address = if host == LOCAL_HOST {
            session.to_string()
        } else {
            remote_address(host, session)
        };
        if let Ok(mut payload) = session_payload(&address) {
            payload.extend_from_slice(&subscriber.to_le_bytes());
            payload.extend_from_slice(&(cols as u16).to_le_bytes());
            payload.extend_from_slice(&(rows as u16).to_le_bytes());
            payload.extend_from_slice(&9u16.to_le_bytes()); // cell w
            payload.extend_from_slice(&18u16.to_le_bytes()); // cell h
            let _ = self.send(&Frame { kind: RESIZE, payload });
        }
    }

    /// Raw input -> INPUT frames (64 KiB chunking as before,
    /// payload built in one allocation per frame). `key` is
    /// the coalescer key (host + session).
    fn send_input(&self, key: &str, data: &[u8]) {
        let (host, session) = split_key(key);
        let address = if host == LOCAL_HOST {
            session.to_string()
        } else {
            remote_address(host, session)
        };
        let Ok(prefix) = session_payload(&address) else { return };
        let chunk_max = TERMINAL_CHUNK
            .saturating_sub(prefix.len()).max(1);
        for chunk in data.chunks(chunk_max) {
            let mut payload = Vec::with_capacity(prefix.len()
                                                 + chunk.len());
            payload.extend_from_slice(&prefix);
            payload.extend_from_slice(chunk);
            let _ = self.send(&Frame { kind: INPUT, payload });
        }
    }

    fn detach(&mut self, host: &str, session: &str) {
        if host == LOCAL_HOST {
            // No output stream while detached: scanned state
            // would go stale, drop it (scanner doc limits).
            self.scanned_subagents.remove(session);
        }
        if let Some(id) = self.attach_by_session
            .remove(&attach_key(host, session)) {
            self.attaches.remove(&id);
            let _ = self.send(&numbered(DETACH, id));
        }
    }

    fn handle_frame(&mut self, frame: Frame) -> io::Result<()> {
        match frame.kind {
            RESPONSE => {
                let Some(reply) = frame.decode_json() else { return Ok(()) };
                let id = reply["id"].as_u64().unwrap_or(0);
                let Some((tag, host, _sent_at, session)) = self.pending.remove(&id) else { return Ok(()) };
                // Response enum externally tagged, value is
                // Result<T, ClientError>: {"Ok": ...} | {"Err": ...}
                let Some((name, result)) = reply["response"].as_object()
                    .and_then(|o| o.iter().next()) else { return Ok(()) };
                let _ = name;
                if let Some(err) = result.get("Err") {
                    let message = err["message"].as_str()
                        .or_else(|| err.as_str())
                        .unwrap_or("本地 Runner 请求失败");
                    if tag == "delegate:follow" {
                        self.followed.remove(&host);
                    }
                    match tag.as_str() {
                        // Auto take-back is best-effort: the
                        // controller banner + 接管尺寸 button is
                        // the visible fallback, not a toast.
                        "autoTakeControl" => {
                            diag(&format!(
                                "auto take_back failed: {message}"));
                        }
                        "delegate:status" => {
                            diag(&format!(
                                "delegate status error: {message}"));
                            if let Some(text) = delegate_nodes_error(
                                &message,
                                self.delegate_computers.is_some()) {
                                emit_error_host("", "nodes", &text);
                            }
                            self.delegate_nodes_part_done(0b01);
                        }
                        "delegate:computers" => {
                            diag(&format!(
                                "delegate computers error: {message}"));
                            if let Some(text) = delegate_nodes_error(
                                &message,
                                self.delegate_computers.is_some()) {
                                emit_error_host("", "nodes", &text);
                            }
                            self.delegate_nodes_part_done(0b10);
                        }
                        "delegate:follow" | "delegate:overview" => {
                            emit_host_state_host(&host, "error",
                                                 message, "delegate");
                            emit_error_host(&host,
                                tag.strip_prefix("delegate:")
                                   .unwrap_or(&tag), message);
                        }
                        _ if !tag.starts_with("overview:")
                            && tag != "appVersion" => {
                            emit_error_host_session(&host, &tag, &session, message);
                        }
                        _ => {}
                    }
                    if let Some(part) = self.overview_part(&tag).map(String::from) {
                        // Degrade: synthesize from whatever we have
                        // (older daemon without mission/archived ops
                        // still yields a direct-session overview).
                        if part.starts_with("mission:") {
                            self.mission_done();
                        } else {
                            self.overview_part_done(&part);
                        }
                    }
                    return Ok(());
                }
                let value = result.get("Ok").cloned().unwrap_or(Value::Null);
                if let Some(part) = self.overview_part(&tag).map(String::from) {
                    match part.as_str() {
                        "projects" => self.latest_projects = value,
                        "entries" => {
                            if let Some(list) = value.as_array() {
                                self.session_kinds = list.iter()
                                    .filter_map(|e| Some((
                                        e["session_id"].as_str()?.to_string(),
                                        e["agent_runtime"].as_str()
                                            .unwrap_or("").to_string())))
                                    .collect();
                            }
                            self.latest_entries = value;
                        }
                        "statuses" => {
                            for line in bg_diag_lines(
                                &value, &mut self.bg_diag_seen) {
                                diag(&line);
                            }
                            self.latest_statuses = value;
                        }
                        "archived" => self.latest_archived = value,
                        "missions" => {
                            // Fan out mission_status per live
                            // mission (members + asks). Capped:
                            // visibility, not a full mission sync.
                            let round = self.overview_round;
                            let ids: Vec<String> = value.as_array()
                                .map(|list| list.iter()
                                    .filter(|m| !m["archived_at"].is_string())
                                    .filter_map(|m| m["id"].as_str()
                                        .map(String::from))
                                    .take(50)
                                    .collect())
                                .unwrap_or_default();
                            let _ = round;
                            self.mission_queue = ids.into();
                            self.pump_missions();
                        }
                        _ if part.starts_with("mission:") => {
                            self.latest_mission_snapshots.push(value);
                            self.mission_done();
                            return Ok(());
                        }
                        _ => {}
                    }
                    self.overview_part_done(&part);
                    return Ok(());
                }
                if let Some(part) = tag.strip_prefix("delegate:") {
                    match part {
                        "status" => {
                            self.delegate_status = Some(value);
                            self.delegate_nodes_part_done(0b01);
                        }
                        "computers" => {
                            self.delegate_computers = Some(value);
                            self.delegate_nodes_part_done(0b10);
                        }
                        "follow" | "unfollow" => {}
                        "overview" => {
                            // RemoteOverview is transparent:
                            // value IS the Overview.
                            let route = self.delegate_route(&host);
                            emit_host_state_host(&host, "connected",
                                "委托连接（本地 Runner）", &route);
                            crate::emit(json!({"event":"overview",
                                "host":host,"overview":value}));
                        }
                        "pair" => {
                            // Paired via PIN: refresh directory,
                            // then connect like a paired host.
                            self.request_delegate_nodes();
                            self.delegate_connect(&host);
                        }
                        "catalog" => {
                            // RemoteResult {result: Catalog};
                            // older shapes may carry runtimes
                            // directly. Only name/available/
                            // enabled cross to Qt (enabled
                            // absent = true, older hosts).
                            let runtimes = value["result"]["runtimes"]
                                .as_array()
                                .or_else(|| value["runtimes"].as_array());
                            if let Some(runtimes) = runtimes {
                                let list: Vec<Value> = runtimes
                                    .iter()
                                    .filter_map(|r| {
                                        let name = r["name"].as_str()?;
                                        Some(json!({
                                            "name": name,
                                            "available": r["available"]
                                                .as_bool().unwrap_or(false),
                                            "enabled": r["enabled"]
                                                .as_bool().unwrap_or(true),
                                        }))
                                    })
                                    .collect();
                                crate::emit(json!({
                                    "event": "hostCatalog",
                                    "host": host,
                                    "runtimes": list}));
                            }
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                if host != LOCAL_HOST {
                    // Delegate remote_request result:
                    // RemoteResult {result, features}; unwrap.
                    if !tag.is_empty() {
                        crate::emit(json!({"event":"result",
                            "host":host,"tag":tag,
                            "result":value["result"]}));
                    }
                    if !tag.is_empty() {
                        // Follow pushes should cover this, but
                        // one fetch keeps create/archive snappy
                        // even if the push is delayed.
                        self.delegate_overview(&host);
                    }
                    return Ok(());
                }
                match tag.as_str() {
                    "appVersion" => {
                        self.app_version = value.as_str().unwrap_or("").to_string();
                        if self.local_active() {
                            emit_host_state("connected",
                                &format!("本地进程 · Runner {}", self.app_version));
                        }
                    }
                    "startChat" | "startShell" | "fork" | "restart" | "resume" => {
                        // SpawnedSession {id,...} (start_chat flattens
                        // it); normalize to {session}.
                        let session = value["id"].as_str()
                            .or_else(|| value["session"].as_str())
                            .unwrap_or("");
                        crate::emit(json!({"event":"result","host":LOCAL_HOST,
                            "tag":tag,"result":{"session":session}}));
                        self.request_overview();
                    }
                    "setPalette" => {
                        diag("terminal_palette written to local daemon");
                    }
                    "autoTakeControl" => {
                        diag("auto take_back ok");
                    }
                    _ => {
                        if !tag.is_empty() {
                            crate::emit(json!({"event":"result","host":LOCAL_HOST,
                                "tag":tag,"result":value}));
                        }
                        self.request_overview();
                    }
                }
            }
            REQUEST_ERROR => {
                let Some(err) = frame.decode_json() else { return Ok(()) };
                // Queue-rejection diagnostics (#7): which tag,
                // how long it waited, how much is still in
                // flight. No session content.
                diag(&format!(
                    "request_error id={} message={} pending={}",
                    err["id"].as_u64().unwrap_or(0),
                    err["message"].as_str().unwrap_or("?"),
                    self.pending.len()));
                let id = err["id"].as_u64().unwrap_or(0);
                if let Some((tag, host, sent_at, session)) = self.pending.remove(&id) {
                    if tag == "delegate:follow" {
                        self.followed.remove(&host);
                    }
                    diag(&format!(
                        "request_error tag={tag} waited={:?}",
                        sent_at.elapsed()));
                    if let Some(part) =
                        self.overview_part(&tag).map(String::from) {
                        // Same degrade as a response error: an old
                        // daemon rejecting mission/archived ops must
                        // not stall the overview round.
                        if part.starts_with("mission:") {
                            self.mission_done();
                        } else {
                            self.overview_part_done(&part);
                        }
                    } else if tag == "delegate:status" {
                        self.delegate_nodes_part_done(0b01);
                        if let Some(text) = delegate_nodes_error(
                            err["message"].as_str()
                                .unwrap_or("本地 Runner 请求失败"),
                            self.delegate_computers.is_some()) {
                            emit_error_host("", "nodes", &text);
                        }
                    } else if tag == "delegate:computers" {
                        self.delegate_nodes_part_done(0b10);
                        if let Some(text) = delegate_nodes_error(
                            err["message"].as_str()
                                .unwrap_or("本地 Runner 请求失败"),
                            self.delegate_computers.is_some()) {
                            emit_error_host("", "nodes", &text);
                        }
                    } else if tag != "appVersion"
                        && tag != "autoTakeControl"
                        // Catalog is best-effort picker narrowing;
                        // failure keeps the fallback list silently.
                        && tag != "delegate:catalog" {
                        emit_error_host_session(&host, &tag, &session,
                            err["message"].as_str().unwrap_or("本地 Runner 请求失败"));
                    }
                }
            }
            EVENT => {
                // Surface input rejection (e.g. terminal
                // controlled elsewhere) instead of silent drops.
                // Delegate pushes: remote/overview {computer,
                // overview}, remote/status (RemoteStatus),
                // remote/connection {computer,state,error,route},
                // remote/session-status {computer,status}.
                if let Some(ev) = frame.decode_json() {
                    let name = ev["event"]["name"].as_str()
                        .unwrap_or("");
                    let payload = &ev["event"]["payload"];
                    match name {
                        "session/input-error" => {
                            let message = payload["message"]
                                .as_str().unwrap_or("输入被拒绝");
                            // Carry the session so Qt can match
                            // the pane: when its controller
                            // banner already explains the
                            // rejection, no raw English toast.
                            let (host, session) =
                                input_error_target(
                                    payload["session_id"]
                                        .as_str().unwrap_or(""));
                            crate::emit(json!({
                                "event":"error","host":host,
                                "tag":"input",
                                "code":if host == LOCAL_HOST {
                                    "local"
                                } else { "delegate" },
                                "session":session,
                                "message":message}));
                        }
                        "remote/overview" => {
                            if let Some(computer) =
                                payload["computer"].as_str() {
                                if self.followed.contains(computer) {
                                    crate::emit(json!({
                                        "event":"overview",
                                        "host":computer,
                                        "overview":payload["overview"]}));
                                }
                            }
                        }
                        "remote/status" => {
                            if !self.remote_suppressed {
                                self.delegate_status =
                                    Some(payload.clone());
                                self.request_delegate_computers();
                            }
                        }
                        "remote/connection" => {
                            if let Some(computer) =
                                payload["computer"].as_str() {
                                if self.followed.contains(computer) {
                                    let state = match payload["state"]
                                        .as_str().unwrap_or("") {
                                        "connected" => "connected",
                                        "reconnecting" => "reconnecting",
                                        "offline" | "paused" =>
                                            "disconnected",
                                        _ => "error",
                                    };
                                    let route = payload["route"]
                                        .as_str().unwrap_or("delegate");
                                    emit_host_state_host(computer,
                                        state,
                                        payload["error"].as_str()
                                            .unwrap_or(""),
                                        route);
                                    if state == "connected" {
                                        self.delegate_overview(
                                            computer);
                                    }
                                }
                            }
                        }
                        "remote/session-status" => {
                            if let Some(computer) =
                                payload["computer"].as_str() {
                                if self.followed.contains(computer) {
                                    let st = &payload["status"];
                                    crate::emit(json!({
                                        "event":"status",
                                        "host":computer,
                                        "session":st["session"],
                                        "status":st["status"],
                                        "reason":st["reason"],
                                        "unread":st["unread"]}));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // Any daemon event may change sessions/status:
                // refresh overview (debounced by poll cadence).
                if self.last_overview.elapsed() > Duration::from_millis(400) {
                    self.request_overview();
                }
            }
            SNAPSHOT => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                let subscriber = bin.u64()?;
                let seq = bin.u64()?;
                match bin.u8()? {
                    0 => {}
                    1 => { bin.take(32)?; } // activity seqs
                    _ => return Err(io::Error::new(
                        io::ErrorKind::InvalidData, "invalid snapshot activity tag")),
                }
                let format_byte = bin.u8()?;
                let unavailable = format_byte & 0x80 != 0;
                let format = match format_byte & 0x7f {
                    0 => "vt",
                    1 => "ghostty",
                    _ => return Err(io::Error::new(
                        io::ErrorKind::InvalidData, "invalid snapshot format tag")),
                };
                let cols = bin.u16()?;
                let rows = bin.u16()?;
                let _cell_w = bin.u16()?;
                let _cell_h = bin.u16()?;
                let unfinished = bin.u64()?;
                let preceding = char::from_u32(bin.u32()?)
                    .map(|c| c.to_string()).unwrap_or_default();
                // Trailing SnapshotHeaderMeta JSON {title_stack,
                // controller}; tolerant: old daemons may omit it.
                let controller = serde_json::from_slice::<Value>(bin.0)
                    .map(|m| normalize_controller(&m["controller"]))
                    .unwrap_or(Value::Null);
                let mut flush = None;
                let mut auto_take_back = None;
                if let Some(attach) = self.attaches.get_mut(&id) {
                    attach.subscriber = subscriber;
                    if local_snapshot_needs_take_back(
                        &attach.host, &controller) {
                        // Desired size, never the foreign grid:
                        // pending is what Qt asked for on attach.
                        let c = if attach.pending_cols > 0 {
                            attach.pending_cols
                        } else { cols as u64 };
                        let r = if attach.pending_rows > 0 {
                            attach.pending_rows
                        } else { rows as u64 };
                        auto_take_back = Some((
                            attach.session.clone(), c, r,
                            controller["kind"].as_str()
                                .unwrap_or("").to_string()));
                    } else if (attach.pending_cols, attach.pending_rows)
                        != (cols as u64, rows as u64) {
                        flush = Some((attach.host.clone(),
                                      attach.session.clone(),
                                      attach.pending_cols,
                                      attach.pending_rows));
                    }
                    attach.snapshot_buf.clear();
                    attach.snapshot_meta = Some(json!({
                        "session": attach.session.clone(),
                        "seq": seq, "cols": cols, "rows": rows,
                        "format": format, "unavailable": unavailable,
                        "unfinishedLen": unfinished,
                        "precedingChar": preceding,
                        "controller": controller,
                    }));
                }
                if let Some((host, session, c, r)) = flush {
                    self.send_resize(&host, &session, subscriber, c, r);
                }
                if let Some((session, c, r, kind)) = auto_take_back {
                    diag(&format!(
                        "auto take_back local session={session} controller={kind} cols={c} rows={r}"));
                    let _ = self.request("terminal_take_back", json!({
                        "session_id": session, "cols": c,
                        "rows": r, "cell_width": 9,
                        "cell_height": 18,
                    }), "autoTakeControl");
                }
                if !self.attaches.contains_key(&id) {
                    // Snapshot for an attach we no longer track
                    // (superseded/detached): log the discriminator
                    // instead of silently dropping content.
                    diag(&format!(
                        "snapshot header for unknown attach id={id} format={format} unavailable={unavailable} cols={cols} rows={rows}"));
                }
            }
            SNAPSHOT_DATA => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                let last = bin.u8()? != 0;
                if let Some(attach) = self.attaches.get_mut(&id) {
                    if attach.snapshot_buf.len() + bin.0.len()
                        > MAX_SNAPSHOT_BYTES {
                        diag(&format!(
                            "snapshot over cap session={} bytes={} cap={MAX_SNAPSHOT_BYTES}: dropping attach",
                            attach.session, attach.snapshot_buf.len()));
                        attach.snapshot_buf.clear();
                        attach.snapshot_buf.shrink_to_fit();
                        attach.snapshot_meta = None;
                        emit_error_host(&attach.host.clone(), "attach",
                            "会话快照过大，已停止加载");
                        let key = attach_key(&attach.host,
                                             &attach.session);
                        self.attach_by_session.remove(&key);
                        self.attaches.remove(&id);
                        return Ok(());
                    }
                    attach.snapshot_buf.extend_from_slice(bin.0);
                    if last {
                        if let Some(mut meta) = attach.snapshot_meta.take() {
                            meta["event"] = json!("snapshot");
                            meta["host"] = json!(attach.host.clone());
                            diag(&format!("snapshot session={} format={} unavailable={} bytes={}",
                                attach.session,
                                meta["format"].as_str().unwrap_or("?"),
                                meta["unavailable"].as_bool().unwrap_or(false),
                                attach.snapshot_buf.len()));
                            meta["data"] = json!(B64.encode(&attach.snapshot_buf));
                            attach.snapshot_buf.clear();
                            attach.snapshot_buf.shrink_to_fit();
                            crate::emit(meta);
                        } else {
                            // Data without a header: the pane
                            // would stay blank; surface an attach
                            // error so Qt retries instead.
                            diag(&format!(
                                "snapshot data without header session={} bytes={}",
                                attach.session,
                                attach.snapshot_buf.len()));
                            attach.snapshot_buf.clear();
                            emit_error_host(&attach.host.clone(),
                                "attach", "会话快照不完整，正在重试…");
                        }
                    }
                } else if last {
                    diag(&format!(
                        "snapshot data for unknown attach id={id}"));
                }
            }
            OUTPUT => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                let seq = bin.u64()?;
                let last = bin.u8()? != 0;
                if let Some(attach) = self.attaches.get_mut(&id) {
                    if attach.output_buf.len() + bin.0.len()
                        > MAX_OUTPUT_BYTES {
                        // Over-cap output chunk: drop it and
                        // resync via re-attach instead of
                        // buffering without limit.
                        diag(&format!(
                            "output over cap session={} bytes={}: resync",
                            attach.session, attach.output_buf.len()));
                        attach.output_buf.clear();
                        attach.output_buf.shrink_to_fit();
                        let (host, session) = (attach.host.clone(),
                                               attach.session.clone());
                        let (c, r) = (attach.pending_cols,
                                      attach.pending_rows);
                        self.attach(&host, &session, c, r);
                        return Ok(());
                    }
                    attach.output_buf.extend_from_slice(bin.0);
                    if last {
                        let data = B64.encode(&attach.output_buf);
                        let mut subagent_changed = false;
                        if attach.host == LOCAL_HOST {
                            let session = attach.session.clone();
                            let active = self.scanned_subagents
                                .entry(session.clone()).or_default();
                            subagent_changed = scan_subagent_osc(
                                &attach.output_buf,
                                &mut attach.osc_tail, active);
                            if subagent_changed {
                                diag(&format!(
                                    "subagent-osc session={session} active={}",
                                    active.len()));
                            }
                        }
                        attach.output_buf.clear();
                        crate::emit(json!({"event":"output",
                            "host":attach.host.clone(),
                            "session":attach.session.clone(),"seq":seq,"data":data}));
                        if subagent_changed {
                            self.request_overview();
                        }
                    }
                }
            }
            RESIZED => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                let _seq = bin.u64()?;
                let cols = bin.u16()?;
                let rows = bin.u16()?;
                let _cell_w = bin.u16().unwrap_or(0);
                let _cell_h = bin.u16().unwrap_or(0);
                let controller = serde_json::from_slice::<Value>(bin.0)
                    .map(|v| normalize_controller(&v))
                    .unwrap_or(Value::Null);
                if let Some(attach) = self.attaches.get(&id) {
                    crate::emit(json!({"event":"resized",
                        "host":attach.host.clone(),
                        "session":attach.session.clone(),"cols":cols,
                        "rows":rows,"controller":controller}));
                }
            }
            RESYNC => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                if let Some(attach) = self.attaches.get(&id) {
                    let (host, session, c, r) = (
                        attach.host.clone(), attach.session.clone(),
                        attach.pending_cols, attach.pending_rows);
                    self.attach(&host, &session, c, r);
                }
            }
            TERMINAL_CLOSED => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                if let Some(attach) = self.attaches.remove(&id) {
                    self.attach_by_session.remove(
                        &attach_key(&attach.host, &attach.session));
                    let is_local = attach.host == LOCAL_HOST;
                    if is_local {
                        self.scanned_subagents.remove(&attach.session);
                    }
                    crate::emit(json!({"event":"closed",
                        "host":attach.host,
                        "session":attach.session,"reason":"会话已停止"}));
                    if is_local { self.request_overview(); }
                }
            }
            ATTACH_ERROR | SNAPSHOT_ERROR => {
                let mut bin = Binary(&frame.payload);
                let id = bin.u64()?;
                let message = String::from_utf8_lossy(bin.0).into_owned();
                let host = match self.attaches.remove(&id) {
                    Some(attach) => {
                        self.attach_by_session.remove(
                            &attach_key(&attach.host,
                                        &attach.session));
                        attach.host
                    }
                    None => LOCAL_HOST.to_string(),
                };
                diag(&format!("attach error host={host}: {message}"));
                emit_error_host(&host, "attach", &message);
            }
            _ => {
                // Unknown frame kind: tolerant — ignore rather than
                // drop the connection (private protocol may grow).
            }
        }
        Ok(())
    }

    fn resize_attach(&mut self, host: &str, session: &str,
                     cols: u64, rows: u64) {
        let key = attach_key(host, session);
        if let Some(id) = self.attach_by_session.get(&key).copied() {
            let subscriber = match self.attaches.get_mut(&id) {
                Some(a) => {
                    a.pending_cols = cols;
                    a.pending_rows = rows;
                    a.subscriber
                }
                None => 0,
            };
            // subscriber 0 = snapshot not arrived yet;
            // the pending size flushes with the snapshot.
            self.send_resize(host, session, subscriber, cols, rows);
        }
    }

    /// Delegate remote-host command (host = computer id).
    fn handle_delegate_cmd(&mut self, cmd: &Value) {
        if self.remote_suppressed { return; }
        let host = cmd["host"].as_str().unwrap_or("");
        let session = cmd["session"].as_str().unwrap_or("");
        let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
        let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
        match cmd["cmd"].as_str().unwrap_or("") {
            "connect" => self.delegate_connect(host),
            // Host catalog (runtimes available/enabled) so the
            // new-session picker lists only agents the host
            // actually offers, like the official picker
            // (boss 2027-01-01: every agent was listed).
            "fetchCatalog" => {
                let _ = self.request_host(
                    "remote_request",
                    json!({"computer": host, "request":
                        {"type": "catalog", "id": 0}}),
                    "delegate:catalog", host);
            }
            "pair" => {
                // PIN use only; opening a pairing window /
                // setting a PIN stays in the official Runner.
                let pin = cmd["pin"].as_str().unwrap_or("");
                let _ = self.request_host(
                    "remote_pair",
                    json!({"computer": host, "pin": pin}),
                    "delegate:pair", host);
            }
            "unpair" => {
                // remote_forget is trust management: not in the
                // allowlist, by design.
                emit_error_host(host, "unpair",
                    "请在官方 Runner 中管理配对");
            }
            // Take over size: re-attach carries take_control=true
            // in the RemoteTerminal config (remote_take_control
            // stays out of the allowlist). Snapshot refreshes.
            "openSession" | "takeControl" =>
                self.attach(host, session, cols, rows),
            "closeSession" => self.detach(host, session),
            "resize" => self.resize_attach(host, session, cols, rows),
            "input" => {
                if let Some(data) = cmd["data"].as_str()
                    .and_then(|d| B64.decode(d).ok()) {
                    self.send_input(&attach_key(host, session), &data);
                }
            }
            "unarchiveSession" => {
                emit_error_host(host, "unarchive",
                    "远程节点协议不支持恢复归档会话");
            }
            "deleteArchivedSession" => {
                // remote_request actions have no
                // delete-session; never fake it via archive.
                emit_error_host(host, "deleteArchived",
                    "远程节点协议不支持删除已归档会话");
            }
            _ => {
                // createChat/createShell/deleteChat/resume/
                // fork/restart/stop/markViewed: ClientMessage
                // via remote_request.
                match crate::remote_message(cmd) {
                    Some((msg, tag)) => {
                        let _ = self.request_host(
                            "remote_request",
                            json!({"computer": host, "request": msg}),
                            tag, host);
                    }
                    None => emit_error_host(host, "command",
                        &format!("未知命令：{}",
                                 cmd["cmd"].as_str().unwrap_or(""))),
                }
            }
        }
    }

    fn handle_cmd(&mut self, cmd: &Value) {
        let session = cmd["session"].as_str().unwrap_or("");
        let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
        let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
        if cmd["cmd"].as_str() == Some("refreshNodes") {
            if self.remote_suppressed {
                self.request_overview();
            } else {
                self.request_delegate_nodes();
            }
            return;
        }
        let host = cmd["host"].as_str().unwrap_or(LOCAL_HOST);
        if host != LOCAL_HOST {
            self.handle_delegate_cmd(cmd);
            return;
        }
        if self.local_suppressed
            && cmd["cmd"].as_str() != Some("setLocalPalette") {
            // Own backend owns 本机; a command routed here
            // is a switch race. Palette sync still writes
            // the official daemon (switch-back consistency).
            return;
        }
        if !self.local_enabled
            && !matches!(cmd["cmd"].as_str().unwrap_or(""),
                         "closeSession" | "setLocalPalette") {
            emit_error_host(LOCAL_HOST, "command",
                "本机节点已关闭（设置 → 账户）");
            return;
        }
        match cmd["cmd"].as_str().unwrap_or("") {
            "openSession" => {
                // Attach != viewed (background tabs attach too);
                // the UI sends markViewed only on actual focus.
                self.attach(LOCAL_HOST, session, cols, rows);
            }
            "closeSession" => self.detach(LOCAL_HOST, session),
            "input" => {
                // Legacy JSON command; Qt uses LocalCmd::Input.
                if let Some(data) = cmd["data"].as_str()
                    .and_then(|d| B64.decode(d).ok()) {
                    self.send_input(
                        &attach_key(LOCAL_HOST, session), &data);
                }
            }
            "resize" => self.resize_attach(LOCAL_HOST, session,
                                           cols, rows),
            "takeControl" => {
                // Official desktop take-back op: sets controller
                // to the desktop group at our size; the daemon
                // pushes resized{controller:desktop} to all.
                let _ = self.request("terminal_take_back", json!({
                    "session_id": session, "cols": cols,
                    "rows": rows, "cell_width": 9,
                    "cell_height": 18,
                }), "takeControl");
            }
            "createChat" => {
                let mut args = json!({
                    "runtime": cmd["runtime"].as_str().unwrap_or("pi"),
                    "cols": cols, "rows": rows,
                });
                for key in ["cwd", "model", "effort"] {
                    if let Some(v) = cmd[key].as_str().filter(|v| !v.is_empty()) {
                        args[key] = json!(v);
                    }
                }
                if let Some(project) = cmd["project"].as_str().filter(|v| !v.is_empty()) {
                    args["project_id"] = json!(project);
                }
                let _ = self.request("session_start_chat",
                    json!({"args": args}), "startChat");
            }
            "createShell" => {
                let mut args = json!({
                    "scope": "Infer", "cols": cols, "rows": rows,
                    "cwd": cmd["cwd"], "worktree": null,
                });
                if cmd["cwd"].is_null() { args["cwd"] = Value::Null; }
                let _ = self.request("session_start_shell_in", args, "startShell");
            }
            "deleteChat" => {
                // Our synthesized tab id is the session id.
                // Shells close (row deleted); chats archive —
                // session_archive_direct rejects shells.
                let tab = if session.is_empty() {
                    cmd["tab"].as_str().filter(|t| !t.is_empty())
                        .unwrap_or(session)
                } else { session };
                if cmd["kind"].as_str() == Some("shell")
                    || self.session_kinds.get(tab).map(|k| k.as_str())
                        == Some("shell") {
                    let _ = self.request("session_close",
                        json!({"session_id": tab}), "archive");
                } else {
                    let _ = self.request("session_archive_direct",
                        json!({"session_id": tab}), "archive");
                }
            }
            "resumeSession" => {
                let _ = self.request("session_resume", json!({
                    "session_id": session, "cols": cols, "rows": rows,
                    "restore_in_main": null,
                }), "resume");
            }
            "forkSession" => {
                let _ = self.request("session_fork", json!({
                    "source_session_id": session,
                    "title": cmd["title"],
                    "cols": cols, "rows": rows,
                }), "fork");
            }
            "restartSession" => {
                let _ = self.request("session_restart", json!({
                    "session_id": session, "cols": cols, "rows": rows,
                }), "restart");
            }
            "stopSession" => {
                // Daemon stop op for the local session.
                let _ = self.request("session_stop",
                    json!({"session_id": session}), "stop");
            }
            "unarchiveSession" => {
                let _ = self.request("session_unarchive", json!({
                    "session_id": session, "restore_in_main": null,
                }), "unarchive");
            }
            "deleteArchivedSession" => {
                // Daemon session_delete refuses non-archived /
                // slot-bound rows; UI confirms first. Result
                // tag refreshes overview (archived list).
                let _ = self.request("session_delete", json!({
                    "session_id": session,
                }), "deleteArchived");
            }
            "markViewed" => {
                let _ = self.request("mark_direct_sessions_viewed",
                    json!({"session_ids":[session]}), "");
            }
            "setLocalPalette" => {
                // Theme sync (boss ruling): write our palette to
                // the local daemon so local agents flip light/
                // dark with the UI. Daemon persists it (official
                // app + remote viewers affected). Tag empty-ish:
                // failures surface as a toast via emit_error.
                let palette = cmd["palette"].clone();
                if palette.is_object() {
                    let _ = self.request("terminal_palette",
                        json!({"palette": palette}), "setPalette");
                }
            }
            other => {
                crate::emit(json!({"event":"error","host":LOCAL_HOST,
                    "tag":"command","code":"unknownCommand",
                    "message":format!("未知命令：{other}")}));
            }
        }
    }
}


fn run_connected(stream: Stream, cmd_rx: &Receiver<LocalCmd>,
                 cmd_tx: &std::sync::mpsc::Sender<LocalCmd>,
                 generation: u64,
                 enabled: &mut bool,
                 suppressed: &mut bool,
                 remote_suppressed: &mut bool,
                 pending_attaches: &mut Vec<Value>,
                 pending_palette: &mut Option<Value>) -> io::Result<()> {
    let writer = Arc::new(Mutex::new(
        stream.try_clone().map_err(|e| e)?));
    // Handshake first (blocking, short): HELLO -> WELCOME/MISMATCH.
    {
        let hello = json!({"exe_sha256": "", "client": "runner-qt"});
        let frame = Frame::json(HELLO, &hello);
        let mut w = writer.lock().unwrap();
        w.write_all(&frame.encode()?)?;
        w.flush()?;
    }
    {
        let mut reader = stream;
        let frame_tx = cmd_tx.clone();
        std::thread::spawn(move || loop {
            match Frame::read(&mut reader) {
                Ok(frame) => {
                    if frame_tx.send(LocalCmd::Frame(
                        generation, Ok(frame))).is_err() { break; }
                }
                Err(e) => {
                    let _ = frame_tx.send(
                        LocalCmd::Frame(generation, Err(e)));
                    break;
                }
            }
        });
    }
    // Welcome must be first frame of this generation. Commands
    // arriving during the handshake are queued, not dropped.
    let mut queued: Vec<LocalCmd> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        let remaining = deadline.saturating_duration_since(
            Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut,
                                      "runnerd welcome timeout"));
        }
        match cmd_rx.recv_timeout(remaining) {
            Ok(LocalCmd::Frame(gen, frame)) if gen == generation => {
                break frame?;
            }
            Ok(LocalCmd::Frame(_, _)) => {} // stale generation
            Ok(cmd) => queued.push(cmd),
            Err(RecvTimeoutError::Timeout) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut,
                                          "runnerd welcome timeout"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted, "reader closed"));
            }
        }
    };
    if first.kind == MISMATCH {
        if *suppressed {
            // 本机 hostState belongs to the own client; the
            // mismatch still breaks delegate remote access.
            emit_error_host("", "nodes",
                "本地 Runner 版本不兼容（协议不匹配），远程节点不可用，请更新官方 Runner");
        } else {
            emit_host_state("error",
                "本地 Runner 版本不兼容（协议不匹配），请更新官方 Runner");
        }
        return Err(io::Error::new(io::ErrorKind::InvalidData, "protocol mismatch"));
    }
    if first.kind != WELCOME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected welcome"));
    }
    let welcome = first.decode_json().unwrap_or(json!({}));
    let pid = welcome["pid"].as_u64().unwrap_or(0);
    if !*suppressed {
        crate::emit(json!({"event":"welcome","host":LOCAL_HOST,"route":"local",
                           "endpoint":endpoint(),"pid":pid}));
        if *enabled {
            emit_host_state("connected", "本地进程");
        } else {
            emit_host_state("disconnected", "本机节点已关闭");
        }
    }

    let mut session = Session::new(writer, *enabled, *suppressed, *remote_suppressed);
    let _ = session.request("app_version", json!({}), "appVersion");
    session.request_overview(); // gated on local_enabled
    session.request_delegate_nodes();
    // Replay attaches queued while disconnected (restored tabs
    // open before the pipe connects; dropping them left panes
    // blank forever because Qt had marked them attached), then
    // commands queued during the handshake.
    if let Some(cmd) = pending_palette.take() {
        diag("replay queued palette on connect");
        session.handle_cmd(&cmd);
    }
    for cmd in pending_attaches.drain(..) {
        diag(&format!("replay queued attach session={}",
            cmd["session"].as_str().unwrap_or("")));
        session.handle_cmd(&cmd);
    }
    let mut coalescer = crate::InputCoalescer::new();
    for cmd in queued {
        handle_local_cmd(&mut session, cmd, enabled,
                         suppressed, remote_suppressed, &mut coalescer);
    }
    if let Some((s, d)) = coalescer.flush() {
        session.send_input(&s, &d);
    }

    // One blocking wait for commands, input and daemon frames:
    // a key frame wakes the loop immediately (was: commands
    // drained only on a 250 ms frame-recv timeout). The timeout
    // is just the 3 s overview cadence.
    loop {
        let wait = Duration::from_secs(3)
            .saturating_sub(session.last_overview.elapsed())
            .max(Duration::from_millis(1));
        let first = match cmd_rx.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted, "reader closed"));
            }
        };
        // Process the wakeup, then drain everything already
        // queued so adjacent inputs coalesce into one frame.
        let mut next = first;
        loop {
            let Some(cmd) = next.take() else { break };
            match cmd {
                LocalCmd::Frame(gen, frame) if gen == generation => {
                    if let Some((s, d)) = coalescer.flush() {
                        session.send_input(&s, &d);
                    }
                    let frame = frame?;
                    session.handle_frame(frame)?;
                }
                LocalCmd::Frame(_, _) => {} // stale generation
                cmd => {
                    handle_local_cmd(&mut session, cmd, enabled,
                                     suppressed, remote_suppressed, &mut coalescer);
                }
            }
            next = cmd_rx.try_recv().ok();
        }
        if let Some((s, d)) = coalescer.flush() {
            session.send_input(&s, &d);
        }
        session.check_overview_timeout();
        if session.last_overview.elapsed() > Duration::from_secs(3) {
            session.request_overview();
        }
    }
}

/// One UI command on the connected session. Input coalesces
/// with adjacent queued inputs; every other command flushes
/// pending input first (ordering preserved). Toggling the
/// 本机 node never closes the pipe: delegate remote access
/// rides it regardless.
fn handle_local_cmd(session: &mut Session, cmd: LocalCmd,
                    enabled: &mut bool,
                    suppressed: &mut bool,
                    remote_suppressed: &mut bool,
                    coalescer: &mut crate::InputCoalescer) {
    match cmd {
        LocalCmd::Input(host, sess, data) => {
            // 本机 off: drop local input instead of erroring
            // per keystroke; remote input is unaffected.
            if host == LOCAL_HOST && !session.local_active() {
                return;
            }
            let key = attach_key(&host, &sess);
            if let Some((fs, fd)) = coalescer.push(key, data) {
                session.send_input(&fs, &fd);
            }
        }
        LocalCmd::Cmd(cmd) => {
            if let Some((s, d)) = coalescer.flush() {
                session.send_input(&s, &d);
            }
            session.handle_cmd(&cmd);
        }
        LocalCmd::SetEnabled(on) => {
            if let Some((s, d)) = coalescer.flush() {
                session.send_input(&s, &d);
            }
            *enabled = on;
            session.local_enabled = on;
            if on {
                // Suppressed: own client owns the 本机
                // announcement; nothing to emit here.
                if session.local_active() {
                    emit_host_state("connected", "本地进程");
                    session.request_overview();
                }
            } else {
                // Detach local panes so output stops; the
                // overview gate stops local notifications.
                let local: Vec<String> = session.attaches.values()
                    .filter(|a| a.host == LOCAL_HOST)
                    .map(|a| a.session.clone()).collect();
                for sess in local {
                    session.detach(LOCAL_HOST, &sess);
                }
                if !session.local_suppressed {
                    emit_host_state("disconnected", "本机节点已关闭");
                }
            }
        }
        LocalCmd::SetSuppressed(on) => {
            if let Some((s, d)) = coalescer.flush() {
                session.send_input(&s, &d);
            }
            *suppressed = on;
            session.local_suppressed = on;
            if on {
                // Hand 本机 to the own daemon: stop official
                // local output; own client announces state.
                let local: Vec<String> = session.attaches.values()
                    .filter(|a| a.host == LOCAL_HOST)
                    .map(|a| a.session.clone()).collect();
                for sess in local {
                    session.detach(LOCAL_HOST, &sess);
                }
            } else if session.local_active() {
                emit_host_state("connected", "本地进程");
                session.request_overview();
            }
        }
        LocalCmd::SetRemoteSuppressed(on) => {
            *remote_suppressed = on;
            session.remote_suppressed = on;
            if on {
                // Own companion client owns remote: drop
                // delegate follows/attaches so no double
                // overview/notification/controller.
                session.followed.clear();
                let remote: Vec<(String,String)> = session.attaches.values()
                    .filter(|a| a.host != LOCAL_HOST)
                    .map(|a| (a.host.clone(), a.session.clone())).collect();
                for (host, sess) in remote { session.detach(&host, &sess); }
                session.delegate_nodes_wait = 0;
                session.delegate_nodes_pending = false;
            } else {
                session.request_delegate_nodes();
            }
        }
        LocalCmd::Frame(_, _) => {} // handled by caller
    }
}

/// Local thread: connect-only with retry. The pipe always
/// runs (delegate remote access needs it even when the 本机
/// node is toggled off). Generation change (official update
/// takeover / daemon restart) surfaces as a disconnect; we
/// reconnect and Qt re-attaches open panes.
pub fn local_thread(cmd_rx: Receiver<LocalCmd>,
                    cmd_tx: std::sync::mpsc::Sender<LocalCmd>,
                    mut enabled: bool,
                    mut suppressed: bool,
                    mut remote_suppressed: bool) {
    let mut announced_down = false;
    let mut generation: u64 = 0;
    // openSession commands received while disconnected, replayed
    // on connect (latest per session wins; closeSession cancels).
    let mut pending_attaches: Vec<Value> = Vec::new();
    // Latest theme palette received while down (startup sync
    // usually beats the pipe); replayed on connect.
    let mut pending_palette: Option<Value> = None;
    loop {
        match connect_stream() {
            Ok(stream) => {
                announced_down = false;
                generation += 1;
                match run_connected(stream, &cmd_rx, &cmd_tx,
                                    generation, &mut enabled,
                                    &mut suppressed, &mut remote_suppressed,
                                    &mut pending_attaches,
                                    &mut pending_palette) {
                    Ok(()) => {}
                    Err(_) => {
                        if !suppressed {
                            emit_host_state("disconnected",
                                "本地 Runner 已断开，正在重连…");
                        }
                    }
                }
            }
            Err(_) => {
                if !announced_down {
                    announced_down = true;
                    if !suppressed {
                        emit_host_state("disconnected",
                            "本地 Runner 未运行，请打开官方 Runner");
                    }
                }
            }
        }
        // Retry cadence, still responsive to toggle/commands.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match cmd_rx.recv_timeout(
                deadline.saturating_duration_since(Instant::now())) {
                Ok(LocalCmd::SetEnabled(on)) => {
                    enabled = on;
                    announced_down = false;
                    break;
                }
                Ok(LocalCmd::SetSuppressed(on)) => {
                    suppressed = on;
                    announced_down = false;
                    break;
                }
                Ok(LocalCmd::SetRemoteSuppressed(on)) => {
                    remote_suppressed = on;
                    announced_down = false;
                    break;
                }
                Ok(LocalCmd::Cmd(cmd)) => {
                    if suppressed
                        && cmd["host"].as_str()
                            .unwrap_or(LOCAL_HOST) == LOCAL_HOST
                        && cmd["cmd"].as_str()
                            != Some("setLocalPalette") {
                        continue;
                    }
                    let host = cmd["host"].as_str()
                        .unwrap_or(LOCAL_HOST).to_string();
                    let session = cmd["session"].as_str()
                        .unwrap_or("").to_string();
                    match cmd["cmd"].as_str().unwrap_or("") {
                        "openSession" => {
                            pending_attaches.retain(|c| !(
                                c["host"].as_str()
                                    .unwrap_or(LOCAL_HOST) == host
                                && c["session"].as_str()
                                    == Some(&session)));
                            diag(&format!(
                                "queue attach while down host={host} session={session}"));
                            pending_attaches.push(cmd);
                        }
                        "closeSession" => {
                            pending_attaches.retain(|c| !(
                                c["host"].as_str()
                                    .unwrap_or(LOCAL_HOST) == host
                                && c["session"].as_str()
                                    == Some(&session)));
                        }
                        "setLocalPalette" => {
                            pending_palette = Some(cmd);
                        }
                        "refreshNodes" => emit_error_host(
                            "", "nodes",
                            "本地 Runner 未运行，无法获取委托节点"),
                        _ => emit_error_host(&host, "",
                            "本地 Runner 未运行，请打开官方 Runner"),
                    }
                }
                Ok(LocalCmd::Input(host, _, _)) => {
                    if !(suppressed && host == LOCAL_HOST) {
                        emit_error_host(&host, "",
                            "本地 Runner 未运行，请打开官方 Runner");
                    }
                }
                Ok(LocalCmd::Frame(_, _)) => {} // stale reader
                Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_session_attributes_errors_exactly() {
        // Delegate resume envelope and local resume op: the
        // UI rolls back only this pane on failure.
        assert_eq!(request_session(&json!({
            "computer":"hp","request":{"type":"resume",
            "id":0,"session":"s1"}})), "s1");
        assert_eq!(request_session(&json!({
            "session_id":"s2"})), "s2");
        assert_eq!(request_session(&json!({
            "request":{"type":"archive","target":
            {"kind":"session","id":"s3"}}})), "s3");
        assert_eq!(request_session(&json!({})), "");
    }

    #[test]
    fn controller_normalizes_to_qt_shape() {
        assert_eq!(normalize_controller(&json!({"kind":"desktop"})),
                   json!({"kind":"you"}));
        assert_eq!(normalize_controller(
            &json!({"kind":"browser","channel":3,"name":"iPhone"})),
            json!({"kind":"browser","name":"iPhone"}));
        assert_eq!(normalize_controller(&json!({"kind":"none"})),
                   json!({"kind":"none"}));
        assert!(normalize_controller(&json!({})).is_null());
    }

    /// #6 regression: a silent fake daemon (welcome, then
    /// waits for the client request) must not block the
    /// client's first write while its reader thread waits
    /// for the next frame. Synchronous pipe handles hung
    /// here for the whole observation window.
    #[test]
    fn local_snapshot_auto_take_back_only_when_not_desktop() {
        // Browser/none local snapshot: reclaim on attach
        // (delegate parity), else input is rejected
        // "terminal is controlled elsewhere" during load.
        assert!(local_snapshot_needs_take_back(
            LOCAL_HOST, &json!({"kind":"browser","name":"iPhone"})));
        assert!(local_snapshot_needs_take_back(
            LOCAL_HOST, &json!({"kind":"none"})));
        // Already ours, unknown (old daemon), and delegate
        // hosts (attach config carries take_control) do not.
        assert!(!local_snapshot_needs_take_back(
            LOCAL_HOST, &json!({"kind":"you"})));
        assert!(!local_snapshot_needs_take_back(
            LOCAL_HOST, &Value::Null));
        assert!(!local_snapshot_needs_take_back(
            "computer-1", &json!({"kind":"browser","name":"x"})));
    }

    #[test]
    fn input_error_target_maps_delegate_address() {
        assert_eq!(input_error_target("s1"),
                   (LOCAL_HOST.to_string(), "s1".to_string()));
        assert_eq!(input_error_target("remote:pc-1:s1"),
                   ("pc-1".to_string(), "s1".to_string()));
        assert_eq!(input_error_target("remote:pc-1:a:b"),
                   ("pc-1".to_string(), "a:b".to_string()));
        assert_eq!(input_error_target("remote::s1"),
                   (LOCAL_HOST.to_string(),
                    "remote::s1".to_string()));
    }

    #[test]
    fn memory_guard_caps_are_bounded() {
        // 60G incident: accumulation buffers must stay capped
        // well below frame size multiples.
        assert!(MAX_SNAPSHOT_BYTES <= 64 * 1024 * 1024);
        assert!(MAX_OUTPUT_BYTES <= 16 * 1024 * 1024);
        assert!(MAX_SNAPSHOT_BYTES > 0 && MAX_OUTPUT_BYTES > 0);
    }

    #[cfg(windows)]
    #[test]
    fn windows_pipe_write_not_blocked_by_pending_read() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        type Handle = *mut core::ffi::c_void;
        extern "system" {
            fn CreateNamedPipeW(name: *const u16, open_mode: u32,
                                pipe_mode: u32, max_instances: u32,
                                out_buffer: u32, in_buffer: u32,
                                timeout: u32,
                                security: *mut core::ffi::c_void)
                                -> Handle;
            fn ConnectNamedPipe(handle: Handle,
                                overlapped: *mut core::ffi::c_void)
                                -> i32;
            fn CloseHandle(handle: Handle) -> i32;
        }
        const PIPE_ACCESS_DUPLEX: u32 = 0x3;
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        let name = format!(r"\\.\pipe\runner-qt-test-{}",
                           std::process::id());
        let wide: Vec<u16> = OsStr::new(&name)
            .encode_wide().chain(Some(0)).collect();
        let server = unsafe {
            CreateNamedPipeW(wide.as_ptr(),
                             PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                             0, 1, 65536, 65536, 0,
                             std::ptr::null_mut())
        };
        assert!(server as isize != -1, "CreateNamedPipeW failed");
        let server_addr = server as usize;
        let daemon = std::thread::spawn(move || {
            let server = server_addr as Handle;
            // Synchronous connect on an overlapped handle
            // still completes when the client opens.
            unsafe { ConnectNamedPipe(server, std::ptr::null_mut()) };
            // Stay silent: read the client request with a
            // plain overlapped read via WinPipe-shaped FFI is
            // overkill; just wait, then close. The client
            // write must complete into the pipe buffer while
            // its own reader is pending.
            std::thread::sleep(Duration::from_millis(800));
            unsafe { CloseHandle(server) };
        });
        std::thread::sleep(Duration::from_millis(50));
        let mut client = Stream::open(&name).unwrap();
        let mut writer = client.try_clone().unwrap();
        // Reader thread blocks waiting for a frame that the
        // silent daemon never sends (until it closes).
        let reader = std::thread::spawn(move || {
            let _ = Frame::read(&mut client);
        });
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        writer.write_all(b"first-request").unwrap();
        writer.flush().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500),
                "write blocked behind pending read: {:?}",
                started.elapsed());
        drop(writer);
        daemon.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn delegate_allowlist_is_strict() {
        for op in DELEGATE_ALLOWED_REMOTE_OPS {
            assert!(delegate_request_allowed(op), "{op}");
        }
        // Account/trust/route management must never pass.
        for op in ["remote_enroll_start", "remote_enroll_confirm",
                   "remote_enroll_cancel", "remote_logout",
                   "remote_reset_identity", "remote_revoke_device",
                   "remote_pair_open", "remote_pair_close",
                   "remote_pair_link", "remote_set_pin",
                   "remote_unlock_pin", "remote_forget",
                   "remote_set_paused", "remote_set_lan",
                   "remote_set_tailscale",
                   "remote_set_route_priority",
                   "remote_set_computer_routes",
                   "remote_set_computer_endpoint",
                   "remote_take_control", "remote_claim_control",
                   "remote_retry", "remote_trust"] {
            assert!(!delegate_request_allowed(op), "{op}");
        }
        // Local-node ops are not remote_* and pass the guard.
        assert!(delegate_request_allowed("session_list_recent_direct"));
        assert!(delegate_request_allowed("terminal_palette"));
    }

    #[test]
    fn delegate_nodes_event_shape() {
        let status = json!({
            "state": {"kind": "connected"},
            "account": {"username": "boss",
                        "display_name": "Boss"},
            "origin": "https://hub.example",
            "host_name": "HP",
            "fingerprint": "aaaa bbbb", "host_id": "7",
            "last_error": null});
        let computers = json!([
            {"id":"aaaa bbbb","name":"desk","online":true,
             "self":true,"paired":true,"activeRoute":"relay"},
            {"id":"cccc dddd","name":"srv","online":true,
             "self":false,"paired":true,"activeRoute":"lan"},
            {"id":"eeee ffff","name":"old","online":false,
             "self":false,"paired":false}]);
        let ev = delegate_nodes_event(&status, &computers, true);
        assert_eq!(ev["event"], "nodes");
        assert_eq!(ev["localEnabled"], true);
        assert!(ev.get("delegateEnabled").is_none());
        assert!(ev.get("directEnabled").is_none());
        assert!(ev.get("endpoints").is_none());
        assert_eq!(ev["selfId"], "aaaa bbbb");
        assert_eq!(ev["username"], "boss");
        assert_eq!(ev["displayName"], "Boss");
        assert_eq!(ev["origin"], "https://hub.example");
        assert_eq!(ev["hostName"], "HP");
        assert_eq!(ev["paired"],
                   json!(["aaaa bbbb", "cccc dddd"]));
        assert_eq!(ev["hosts"].as_array().unwrap().len(), 3);
        assert_eq!(ev["hosts"][0]["self"], true);
        // Malformed inputs degrade, never panic.
        let bare = delegate_nodes_event(&Value::Null,
                                        &Value::Null, false);
        assert_eq!(bare["hosts"].as_array().unwrap().len(), 0);
        assert_eq!(bare["selfId"], "");
        // Diag summary: counts only, no names/ids.
        let line = delegate_nodes_diag(&status, &computers);
        assert_eq!(line, "delegate nodes state=connected \
            error=- hosts=3 self=1 paired=2 online=2");
        assert!(!line.contains("desk"));
    }

    #[test]
    fn delegate_nodes_timeout_error_text() {
        let raw = "request remote_computers timed out after 45000 ms";
        // Cached list: silent, stale list keeps showing.
        assert_eq!(delegate_nodes_error(raw, true), None);
        // No cache: Chinese explanation, no raw protocol text.
        let text = delegate_nodes_error(raw, false).unwrap();
        assert!(text.contains("超时") && text.contains("45"));
        assert!(!text.contains("remote_computers"));
        // Other errors pass through.
        assert_eq!(delegate_nodes_error("boom", true).as_deref(),
                   Some("boom"));
    }

    #[test]
    fn delegate_attach_payload_shape() {
        // Local: plain session payload, no config.
        assert_eq!(attach_payload(LOCAL_HOST, "s1", 80, 24).unwrap(),
                   session_payload("s1").unwrap());
        // Delegate: remote address + RemoteTerminal JSON.
        let payload = attach_payload("cccc dddd", "s1", 100, 30)
            .unwrap();
        let mut bin = Binary(&payload);
        let len = bin.u16().unwrap() as usize;
        let address = String::from_utf8(
            bin.take(len).unwrap().to_vec()).unwrap();
        assert_eq!(address, "remote:cccc dddd:s1");
        let config: Value = serde_json::from_slice(bin.0).unwrap();
        assert_eq!(config, json!({
            "computer": "cccc dddd", "session": "s1",
            "cols": 100, "rows": 30,
            "cell_width": 9, "cell_height": 18,
            "take_control": true}));
        assert_eq!(remote_address("h", "s"), "remote:h:s");
    }

    /// Delegate wire shapes against a socketpair: connect =
    /// remote_follow + remote_overview, createChat =
    /// remote_request(startChat), openSession/input/resize use
    /// the remote address, unpair sends nothing (no forget).
    #[cfg(unix)]
    #[test]
    fn delegate_session_wire_shapes() {
        use std::os::unix::net::UnixStream;
        let (mut peer, mine) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut session = Session::new(
            Arc::new(Mutex::new(mine)), true, false, false);
        let read_req = |peer: &mut UnixStream| {
            let frame = Frame::read(peer).unwrap();
            assert_eq!(frame.kind, REQUEST);
            let call = frame.decode_json().unwrap();
            let (name, args) = call["request"].as_object()
                .unwrap().iter().next().unwrap();
            (name.clone(), args.clone())
        };
        session.handle_cmd(&json!({"cmd":"connect",
            "host":"cccc dddd","name":"srv"}));
        assert_eq!(read_req(&mut peer),
            ("remote_follow".into(),
             json!({"computer":"cccc dddd","follow":true})));
        assert_eq!(read_req(&mut peer),
            ("remote_overview".into(),
             json!({"computer":"cccc dddd"})));
        session.handle_cmd(&json!({"cmd":"createChat",
            "host":"cccc dddd","cols":80,"rows":24}));
        let (name, args) = read_req(&mut peer);
        assert_eq!(name, "remote_request");
        assert_eq!(args["computer"], "cccc dddd");
        assert_eq!(args["request"]["type"], "startChat");
        assert_eq!(args["request"]["runtime"], "pi");
        session.handle_cmd(&json!({"cmd":"pair",
            "host":"eeee ffff","pin":"123456"}));
        assert_eq!(read_req(&mut peer),
            ("remote_pair".into(),
             json!({"computer":"eeee ffff","pin":"123456"})));
        // unpair: error event only, nothing on the wire.
        session.handle_cmd(&json!({"cmd":"unpair",
            "host":"cccc dddd"}));
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(Frame::read(&mut peer).is_err(),
                "unpair must not send remote_forget");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // Attach + input + resize carry the remote address.
        session.handle_cmd(&json!({"cmd":"openSession",
            "host":"cccc dddd","session":"s1",
            "cols":80,"rows":24}));
        let frame = Frame::read(&mut peer).unwrap();
        assert_eq!(frame.kind, ATTACH);
        let mut bin = Binary(&frame.payload);
        let _id = bin.u64().unwrap();
        let len = bin.u16().unwrap() as usize;
        assert_eq!(bin.take(len).unwrap(), b"remote:cccc dddd:s1");
        let config: Value = serde_json::from_slice(bin.0).unwrap();
        assert_eq!(config["take_control"], true);
        session.send_input(&attach_key("cccc dddd", "s1"), b"ls\r");
        let frame = Frame::read(&mut peer).unwrap();
        assert_eq!(frame.kind, INPUT);
        let mut bin = Binary(&frame.payload);
        let len = bin.u16().unwrap() as usize;
        assert_eq!(bin.take(len).unwrap(), b"remote:cccc dddd:s1");
        assert_eq!(bin.0, b"ls\r");
        // Guard: a forbidden op never reaches the wire even if
        // some future caller asks for it.
        assert!(session.request_host("remote_forget",
            json!({"computer":"cccc dddd"}), "x", "cccc dddd")
            .is_err());
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(Frame::read(&mut peer).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn delegate_follow_failure_allows_retry() {
        use std::os::unix::net::UnixStream;
        let (mut peer, mine) = UnixStream::pair().unwrap();
        let mut session = Session::new(Arc::new(Mutex::new(mine)), true, false, false);
        session.delegate_connect("host");
        let follow = Frame::read(&mut peer).unwrap().decode_json().unwrap();
        assert!(follow["request"].get("remote_follow").is_some());
        let follow_id = follow["id"].as_u64().unwrap();
        let overview = Frame::read(&mut peer).unwrap();
        assert!(overview.decode_json().unwrap()["request"]
            .get("remote_overview").is_some());
        session.handle_frame(Frame::json(RESPONSE, &json!({
            "id": follow_id,
            "response": {"remote_follow": {"Err": {"message":"offline"}}}
        }))).unwrap();
        assert!(!session.followed.contains("host"));
        session.delegate_connect("host");
        let retry = Frame::read(&mut peer).unwrap().decode_json().unwrap();
        assert!(retry["request"].get("remote_follow").is_some());
    }

    /// 本机 off: local commands/overview are gated, delegate
    /// remote commands still reach the wire.
    #[cfg(unix)]
    #[test]
    fn local_disabled_gates_local_not_delegate() {
        use std::os::unix::net::UnixStream;
        let (mut peer, mine) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut session = Session::new(
            Arc::new(Mutex::new(mine)), false, false, false);
        session.request_overview();
        session.handle_cmd(&json!({"cmd":"createChat",
            "host":"local","cols":80,"rows":24}));
        assert!(Frame::read(&mut peer).is_err(),
                "local off must not send local requests");
        session.handle_cmd(&json!({"cmd":"connect",
            "host":"cccc dddd","name":"srv"}));
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let frame = Frame::read(&mut peer).unwrap();
        assert!(frame.decode_json().unwrap()["request"]
            .get("remote_follow").is_some());
    }

    #[test]
    fn refresh_gate_coalesces() {
        // #7: triggers during a round collapse to one pending
        // round; finish runs it exactly once.
        let mut gate = RefreshGate::default();
        assert!(gate.request());
        assert!(!gate.request());
        assert!(!gate.request());
        assert!(gate.finish());
        assert!(gate.request());
        assert!(!gate.finish());
        assert!(gate.request());
    }

    #[test]
    fn frame_round_trip() {
        let frame = Frame::json(HELLO, &json!({"exe_sha256":"","client":"runner-qt"}));
        let bytes = frame.encode().unwrap();
        let decoded = Frame::read(&mut bytes.as_slice()).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(decoded.decode_json().unwrap()["client"], "runner-qt");
    }

    #[test]
    fn frame_rejects_bad_length() {
        assert!(Frame::read(&mut [0u8; 4].as_slice()).is_err());
        let huge = (MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(Frame::read(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn session_payload_layout() {
        let payload = session_payload("abc").unwrap();
        assert_eq!(payload, vec![3, 0, b'a', b'b', b'c']);
    }

    #[test]
    fn status_mapping() {
        let (s, u, since) = map_status(Some(&json!({
            "lifecycle":"running","unread_since":123,
            "observation":{"activity":"working","interactions":[]}})), "running");
        assert_eq!((s.as_str(), u, since), ("working", true, 123));
        let (s, _, _) = map_status(Some(&json!({
            "lifecycle":"running",
            "observation":{"activity":"idle",
                "interactions":[{"id":"1","reason":"approval"}]}})), "running");
        assert_eq!(s, "needsYou");
        // #1556: idle root + background child records = working.
        let (s, _, _) = map_status(Some(&json!({
            "lifecycle":"running",
            "observation":{"activity":"idle","interactions":[],
                "program_status":{"background_tasks":2}}})), "running");
        assert_eq!(s, "working");
        let (s, _, _) = map_status(Some(&json!({
            "lifecycle":"running",
            "observation":{"activity":"ready","interactions":[],
                "background":true}})), "running");
        assert_eq!(s, "working");
        let (s, _, _) = map_status(Some(&json!({
            "lifecycle":"running",
            "observation":{"activity":"idle","interactions":[],
                "program_status":{"background_tasks":0}}})), "running");
        assert_eq!(s, "idle");
        let (s, _, _) = map_status(Some(&json!({"lifecycle":"stopped"})), "running");
        assert_eq!(s, "stopped");
        let (s, u, _) = map_status(None, "crashed");
        assert_eq!((s.as_str(), u), ("stopped", false));
    }

    #[test]
    fn bg_diag_logs_first_idle_zero() {
        // Regression: idle + background_tasks=0 at first sight
        // must log (the pi-emits-nothing evidence), repeat
        // snapshots must not, transitions must.
        let mut seen = std::collections::HashMap::new();
        let idle0 = json!({"s1":{"lifecycle":"running",
            "observation":{"activity":"idle",
                "program_status":{"background_tasks":0}}}});
        let lines = bg_diag_lines(&idle0, &mut seen);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("background_tasks=0"), "{}", lines[0]);
        assert!(bg_diag_lines(&idle0, &mut seen).is_empty());
        let idle2 = json!({"s1":{"lifecycle":"running",
            "observation":{"activity":"idle",
                "program_status":{"background_tasks":2}}}});
        let lines = bg_diag_lines(&idle2, &mut seen);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("background_tasks=2"), "{}", lines[0]);
    }


    #[test]
    fn subagent_osc_scan() {
        let mut tail = Vec::new();
        let mut active = HashSet::new();
        // Root pi record and foreign app: ignored.
        assert!(!scan_subagent_osc(
            b"\x1b]7501;state=idle:app=pi\x1b\\", &mut tail, &mut active));
        // Child working (BEL terminator), split across chunks.
        assert!(!scan_subagent_osc(
            b"text\x1b]7501;state=working:app=pi-sub", &mut tail, &mut active));
        assert!(scan_subagent_osc(
            b"agents:id=subagents/abc123\x07more", &mut tail, &mut active));
        assert_eq!(active.len(), 1);
        // Repeat working: no change. Blocked still active.
        assert!(!scan_subagent_osc(
            b"\x1b]7501;state=blocked:app=pi-subagents:id=subagents/abc123\x1b\\",
            &mut tail, &mut active));
        assert_eq!(active.len(), 1);
        // Done removes.
        assert!(scan_subagent_osc(
            b"\x1b]7501;state=done:app=pi-subagents:id=subagents/abc123\x1b\\",
            &mut tail, &mut active));
        assert!(active.is_empty());
    }

    #[test]
    fn overview_synthesis_shape() {
        let overview = synthesize_overview(
            &json!([{"id":"p1","name":"proj","cwd":"/tmp"}]),
            &json!([
                {"session_id":"s1","project_id":"p1","agent_runtime":"pi",
                 "display_name":"pi chat","status":"running","title":null,
                 "live_title":"live","cwd":"/tmp","resumable":true,
                 "archived_at":null},
                {"session_id":"s2","project_id":null,"agent_runtime":"shell",
                 "display_name":"shell","status":"stopped","title":"term",
                 "cwd":null,"resumable":false,"archived_at":null},
                {"session_id":"s3","agent_runtime":"pi","display_name":"old",
                 "status":"stopped","archived_at":"2026-01-01"},
            ]),
            &json!({"s1":{"lifecycle":"running","unread_since":null,
                "observation":{"activity":"working","interactions":[]}}}),
            &[],
            &json!([]),
        );
        assert_eq!(overview["projects"][0]["name"], "proj");
        assert_eq!(overview["sessions"]["s1"]["title"], "live");
        assert_eq!(overview["sessions"]["s1"]["status"], "working");
        assert_eq!(overview["sessions"]["s1"]["kind"], "chat");
        assert_eq!(overview["sessions"]["s2"]["kind"], "shell");
        assert_eq!(overview["sessions"]["s2"]["status"], "stopped");
        assert!(overview["sessions"].get("s3").is_none());
        assert_eq!(overview["tabs"].as_array().unwrap().len(), 2);
        assert_eq!(overview["tabs"][0]["panes"]["session"], "s1");
        assert_eq!(overview["tabs"][0]["project"], "p1");
        assert_eq!(overview["missions"].as_array().unwrap().len(), 0);
        assert_eq!(overview["archived"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn overview_synthesis_missions_and_archived() {
        let snapshots = vec![json!({
            "mission": {"id":"m1","project_id":"p1","title":"Fix it",
                        "status":"running","cwd":"/tmp",
                        "pinned_at":null,"archived_at":null},
            "phase": "needs_you",
            "crew": {"name":"duo"},
            "sessions": [
                {"id":"a1","handle":"coder","lead":true,
                 "runtime":"pi","status":"running","cwd":"/tmp",
                 "live_title":"Coder"},
                {"id":"a2","handle":"shell","lead":false,
                 "runtime":"shell","status":"running","cwd":"/tmp",
                 "live_title":null},
            ],
            "pending_asks": [
                {"question_id":"q1","asker":"coder",
                 "prompt":"Run tests?","choices":["Yes","No"]},
            ],
        })];
        let overview = synthesize_overview(
            &json!([{"id":"p1","name":"proj","cwd":"/tmp"}]),
            &json!([]),
            &json!({"a1":{"lifecycle":"running","unread_since":5,
                "observation":{"activity":"idle",
                    "interactions":[{"id":"1","reason":"answer"}]}}}),
            &snapshots,
            &json!([{"session_id":"old1","project_id":"p1",
                     "agent_runtime":"pi","display_name":"old chat",
                     "title":null,"live_title":null,"cwd":"/tmp"}]),
        );
        let mission = &overview["missions"][0];
        assert_eq!(mission["title"], "Fix it");
        assert_eq!(mission["crew"], "duo");
        assert_eq!(mission["state"], "running");
        assert_eq!(mission["phase"], "needsYou");
        assert_eq!(mission["members"][0]["handle"], "coder");
        assert_eq!(mission["members"][0]["session"], "a1");
        assert_eq!(mission["shells"][0], "a2");
        assert_eq!(mission["asks"][0]["from"], "coder");
        assert_eq!(mission["asks"][0]["prompt"], "Run tests?");
        assert_eq!(overview["sessions"]["a1"]["kind"], "agent");
        assert_eq!(overview["sessions"]["a1"]["status"], "needsYou");
        assert_eq!(overview["sessions"]["a1"]["unread"], true);
        assert_eq!(overview["sessions"]["a2"]["kind"], "shell");
        assert_eq!(overview["archived"][0]["session"], "old1");
        assert_eq!(overview["archived"][0]["title"], "old chat");
        // Malformed parts degrade instead of failing.
        let bare = synthesize_overview(
            &Value::Null, &Value::Null, &Value::Null,
            &[json!({"nope":1})], &Value::Null);
        assert_eq!(bare["missions"].as_array().unwrap().len(), 0);
        assert_eq!(bare["tabs"].as_array().unwrap().len(), 0);
    }
    /// End-to-end against a fake daemon on a unix socket:
    /// handshake client name, overview synthesis, attach
    /// snapshot+output, input frame. Unix only (Windows pipe
    /// path shares the same frame logic).
    #[cfg(unix)]
    #[test]
    fn fake_daemon_end_to_end() {
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir()
            .join(format!("rq-local-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("runnerd.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        std::env::set_var("RUNNER_QT_LOCAL_ENDPOINT", &sock);
        std::env::set_var("RUNNER_QT_STATE", dir.join("state.json"));

        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<LocalCmd>();
        let (event_tx, event_rx) = std::sync::mpsc::channel::<Value>();
        // Capture emit() via the real callback registration.
        static TX: std::sync::OnceLock<
            std::sync::Mutex<Option<std::sync::mpsc::Sender<Value>>>> =
            std::sync::OnceLock::new();
        *TX.get_or_init(|| std::sync::Mutex::new(None))
            .lock().unwrap() = Some(event_tx);
        extern "C" fn cb(json: *const std::ffi::c_char,
                         _ctx: *mut std::ffi::c_void) {
            let text = unsafe { std::ffi::CStr::from_ptr(json) }
                .to_string_lossy().into_owned();
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(tx) = TX.get().unwrap().lock().unwrap().as_ref() {
                    let _ = tx.send(v);
                }
            }
        }
        crate::rq_init(cb, std::ptr::null_mut());

        let daemon = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let hello = Frame::read(&mut stream).unwrap();
            assert_eq!(hello.kind, HELLO);
            let hello_json = hello.decode_json().unwrap();
            assert_eq!(hello_json["client"], "runner-qt");
            assert_eq!(hello_json["exe_sha256"], "");
            let welcome = Frame::json(WELCOME, &json!({
                "exe_sha256":"x","pid":42,
                "started_at":"2026-12-21T00:00:00Z","app_clients":1}));
            stream.write_all(&welcome.encode().unwrap()).unwrap();
            let mut attach_id = 0u64;
            let mut received: Vec<u8> = Vec::new();
            let mut take_back: Option<Value> = None;
            loop {
                let frame = match Frame::read(&mut stream) {
                    Ok(f) => f,
                    Err(_) => break,
                };
                match frame.kind {
                    REQUEST => {
                        let call = frame.decode_json().unwrap();
                        let id = call["id"].as_u64().unwrap();
                        let (name, _) = call["request"].as_object()
                            .unwrap().iter().next().unwrap();
                        assert!(delegate_request_allowed(name),
                                "remote_* outside allowlist: {name}");
                        if name == "terminal_take_back" {
                            take_back = Some(
                                call["request"][name].clone());
                        }
                        let value = match name.as_str() {
                            "app_version" => json!("0.22.0"),
                            "remote_status" => json!({
                                "state":{"kind":"connected"},
                                "account":{"username":"boss"},
                                "fingerprint":"self-fp",
                                "host_id":"7","last_error":null}),
                            "remote_computers" => json!([{
                                "id":"self-fp","name":"desk",
                                "online":true,"self":true,
                                "paired":true,
                                "activeRoute":"relay"}]),
                            "project_list" => json!([{
                                "id":"p1","name":"proj","cwd":"/tmp"}]),
                            "session_list_recent_direct" => json!([{
                                "session_id":"s1","project_id":"p1",
                                "agent_runtime":"pi",
                                "display_name":"pi chat",
                                "status":"running","title":null,
                                "live_title":null,"cwd":"/tmp",
                                "resumable":true,"archived_at":null}]),
                            "session_status_snapshot" => json!({"s1":{
                                "lifecycle":"running","unread_since":null,
                                "observation":{"activity":"working",
                                    "interactions":[]}}}),
                            "mission_list" => json!([{
                                "id":"m1","title":"Mission",
                                "status":"running","archived_at":null}]),
                            "mission_status" => json!({
                                "mission":{"id":"m1","project_id":"p1",
                                    "title":"Mission","status":"running",
                                    "cwd":"/tmp","pinned_at":null,
                                    "archived_at":null},
                                "phase":"needs_you",
                                "crew":{"name":"duo"},
                                "sessions":[{"id":"a1","handle":"coder",
                                    "lead":true,"runtime":"pi",
                                    "status":"running","cwd":"/tmp",
                                    "live_title":"Coder"}],
                                "pending_asks":[{"question_id":"q1",
                                    "asker":"coder","prompt":"Go?",
                                    "choices":null}]}),
                            "session_list_archived" => json!([{
                                "session_id":"old1","project_id":"p1",
                                "agent_runtime":"pi",
                                "display_name":"old","title":null,
                                "live_title":null,"cwd":"/tmp"}]),
                            _ => json!(null),
                        };
                        let mut response = serde_json::Map::new();
                        response.insert(name.clone(), json!({"Ok": value}));
                        let reply = json!({"id": id,
                            "response": Value::Object(response)});
                        stream.write_all(
                            &Frame::json(RESPONSE, &reply).encode().unwrap()
                        ).unwrap();
                    }
                    ATTACH => {
                        let mut bin = Binary(&frame.payload);
                        attach_id = bin.u64().unwrap();
                        // Snapshot header (vt format) + data + output.
                        let mut header = numbered(SNAPSHOT, attach_id);
                        header.payload.extend_from_slice(&7u64.to_le_bytes());
                        header.payload.extend_from_slice(&10u64.to_le_bytes());
                        header.payload.push(0); // no activity
                        header.payload.push(0); // vt, available
                        header.payload.extend_from_slice(&80u16.to_le_bytes());
                        header.payload.extend_from_slice(&24u16.to_le_bytes());
                        header.payload.extend_from_slice(&9u16.to_le_bytes());
                        header.payload.extend_from_slice(&18u16.to_le_bytes());
                        header.payload.extend_from_slice(&0u64.to_le_bytes());
                        header.payload.extend_from_slice(&u32::MAX.to_le_bytes());
                        // Browser-held control: attach must
                        // auto take_back (else load-time input
                        // is rejected controlled-elsewhere).
                        header.payload.extend_from_slice(
                            br#"{"controller":{"kind":"browser","channel":3,"name":"iPhone"}}"#);
                        stream.write_all(&header.encode().unwrap()).unwrap();
                        let mut data = numbered(SNAPSHOT_DATA, attach_id);
                        data.payload.push(1);
                        data.payload.extend_from_slice(b"hello");
                        stream.write_all(&data.encode().unwrap()).unwrap();
                        let mut out = numbered(OUTPUT, attach_id);
                        out.payload.extend_from_slice(&11u64.to_le_bytes());
                        out.payload.push(1);
                        out.payload.extend_from_slice(b"world");
                        stream.write_all(&out.encode().unwrap()).unwrap();
                    }
                    INPUT => {
                        let mut bin = Binary(&frame.payload);
                        let len = bin.u16().unwrap() as usize;
                        let _session = bin.take(len).unwrap();
                        // Raw fast-path bytes, coalesced or not:
                        // three rq_input calls, one byte stream.
                        received.extend_from_slice(bin.0);
                        if received.len() >= 5 { break; }
                    }
                    _ => {}
                }
            }
            (attach_id, received, take_back)
        });

        // Wait for overview, then open the session.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_overview = false;
        while Instant::now() < deadline && !saw_overview {
            if let Ok(ev) = event_rx.recv_timeout(Duration::from_millis(200)) {
                if ev["event"] == "overview" && ev["host"] == "local" {
                    assert_eq!(ev["overview"]["sessions"]["s1"]["status"],
                               "working");
                    assert_eq!(ev["overview"]["missions"][0]["phase"],
                               "needsYou");
                    assert_eq!(ev["overview"]["missions"][0]["asks"][0]
                                   ["prompt"], "Go?");
                    assert_eq!(ev["overview"]["archived"][0]["session"],
                               "old1");
                    saw_overview = true;
                }
            }
        }
        assert!(saw_overview, "local overview not emitted");
        crate::rq_command(std::ffi::CString::new(
            r#"{"cmd":"openSession","host":"local","session":"s1","cols":80,"rows":24}"#
        ).unwrap().as_ptr());
        let mut saw_snapshot = false;
        let mut saw_output = false;
        while Instant::now() < deadline && !(saw_snapshot && saw_output) {
            if let Ok(ev) = event_rx.recv_timeout(Duration::from_millis(200)) {
                match ev["event"].as_str() {
                    Some("snapshot") => {
                        assert_eq!(B64.decode(ev["data"].as_str().unwrap())
                            .unwrap(), b"hello");
                        saw_snapshot = true;
                    }
                    Some("output") => {
                        assert_eq!(B64.decode(ev["data"].as_str().unwrap())
                            .unwrap(), b"world");
                        saw_output = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_snapshot && saw_output);
        // Input fast path: raw bytes via rq_input, and it must
        // wake the local loop immediately (the old loop drained
        // commands only every 250 ms).
        let sent_at = Instant::now();
        for chunk in [&b"l"[..], &b"s"[..], &b"\r\x1b[A"[..]] {
            crate::rq_input(
                std::ffi::CString::new("local").unwrap().as_ptr(),
                std::ffi::CString::new("s1").unwrap().as_ptr(),
                chunk.as_ptr(), chunk.len());
        }
        let _ = cmd_tx;
        let _ = cmd_rx;
        let (_attach, received, take_back) = daemon.join().unwrap();
        assert_eq!(received, b"ls\r\x1b[A");
        let take_back = take_back.expect(
            "browser-controlled local snapshot must auto take_back");
        assert_eq!(take_back["session_id"], "s1");
        assert_eq!(take_back["cols"], 80);
        assert_eq!(take_back["rows"], 24);
        assert!(sent_at.elapsed() < Duration::from_millis(200),
                "local input took {:?} (250 ms poll is back?)",
                sent_at.elapsed());
    }

    /// Own backend: 本机 commands/overview never reach the
    /// official pipe (own_client owns them), delegate
    /// remote still does, palette sync still writes.
    #[cfg(unix)]
    #[test]
    fn local_suppressed_gates_local_not_delegate() {
        use std::os::unix::net::UnixStream;
        let (mut peer, mine) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut session = Session::new(
            Arc::new(Mutex::new(mine)), true, true, false);
        assert!(!session.local_active());
        session.request_overview();
        session.handle_cmd(&json!({"cmd":"createChat",
            "host":"local","cols":80,"rows":24}));
        session.handle_cmd(&json!({"cmd":"openSession",
            "host":"local","session":"own-1",
            "cols":80,"rows":24}));
        assert!(Frame::read(&mut peer).is_err(),
                "own backend must not send local requests");
        session.handle_cmd(&json!({"cmd":"setLocalPalette",
            "host":"local","palette":{"background":"#000000"}}));
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let frame = Frame::read(&mut peer).unwrap();
        assert!(frame.decode_json().unwrap()["request"]
            .get("terminal_palette").is_some(),
                "palette sync still writes official daemon");
        session.handle_cmd(&json!({"cmd":"connect",
            "host":"cccc dddd","name":"srv"}));
        let frame = Frame::read(&mut peer).unwrap();
        assert!(frame.decode_json().unwrap()["request"]
            .get("remote_follow").is_some());
    }

}
