//! Own-daemon core skeleton (P0, platform-independent).
//!
//! This module is the session registry for runner-qt's own
//! runnerd subset (`runner-qt.exe --daemon`, see
//! `docs/protocol/04-p0-plan.md`). It deliberately contains no
//! PTY, pipe, hub or process code: the platform layer (ConPTY
//! spawn / named-pipe server / hub relay / iOS companion
//! transport) drives it through two narrow surfaces:
//!
//! * inbound: [`Registry::handle_command`] takes the existing
//!   rq JSON commands (`createChat`, `createShell`,
//!   `openSession`, ...) and [`Registry::push_output`] /
//!   [`Registry::on_exit`] take PTY output and process exits;
//! * outbound: every call returns an [`Outcome`] of rq-shaped
//!   JSON events (`overview` / `snapshot` / `output` /
//!   `status` / `result` / `closed` / `resized` / `error`,
//!   byte-for-byte the shapes `core/src/local.rs` already
//!   emits to Qt) plus [`Effect`]s the platform layer must
//!   perform (spawn / kill / resize / write input).
//!
//! Because the registry scans *all* PTY output itself, OSC
//! 7501 status works for sessions nobody has attached --
//! including `app=pi-subagents` child records, which lift an
//! idle pi root to `working` (upstream #1556; the qt-side
//! workaround in `local.rs::scan_subagent_osc` can only see
//! attached panes).
//!
//! Wiring note: this file is not yet declared in `lib.rs`
//! (`mod daemon;` plus `--daemon` routing is the next step);
//! it is self-contained against serde_json/base64 only.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Default per-session replay cap (plan §3.6: 4 MiB). The cap
/// is mandatory -- an unbounded snapshot buffer is how the
/// official path once ate 60 GB (see `local.rs`
/// MAX_SNAPSHOT_BYTES).
pub const DEFAULT_RING_CAP: usize = 4 * 1024 * 1024;

/// OSC 7501 body cap, mirroring the vendor parser limit
/// documented in `docs/protocol/03-session-status.md` §5.1.
const OSC_BODY_CAP: usize = 4087;
/// Record-table cap (03 §5.2: 256 records, oldest evicted).
const OSC_RECORD_CAP: usize = 256;

// ----------------------------------------------------------------
// Presets and launch specs
// ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Chat,
    Shell,
}

impl SessionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionKind::Chat => "chat",
            SessionKind::Shell => "shell",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat" => Some(SessionKind::Chat),
            "shell" => Some(SessionKind::Shell),
            _ => None,
        }
    }
}

/// How to start one preset process. `args` is the structured
/// form; `args_tail` is the raw free-text tail custom
/// terminals carry today (e.g. `/k init.bat` for program
/// `cmd`), passed through verbatim so existing preset
/// semantics (quoting left to the user) do not change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LaunchSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub args_tail: String,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Extra environment overlaid on the daemon's own env.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl LaunchSpec {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            args_tail: String::new(),
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.program.trim().is_empty() {
            return Err("启动程序不能为空".to_string());
        }
        Ok(())
    }

    /// `.bat` / `.cmd` cannot be CreateProcess'd directly;
    /// they need the `cmd.exe /d /c` wrapper (plan §3.4).
    /// pi on Windows is expected to be such a shim.
    pub fn is_batch_program(&self) -> bool {
        let lower = self.program.to_ascii_lowercase();
        lower.ends_with(".bat") || lower.ends_with(".cmd")
    }

    /// `.ps1` likewise cannot be CreateProcess'd directly
    /// (os error 193, "%1 is not a valid Win32
    /// application"). It reaches here when PATHEXT contains
    /// `.PS1` (boss's pi is `pi.ps1` only) or the preset
    /// names the script explicitly; wrap it in
    /// `powershell.exe -File` instead of failing.
    pub fn is_powershell_program(&self) -> bool {
        self.program.to_ascii_lowercase().ends_with(".ps1")
    }

    /// Windows command line for CreateProcess. Pure string
    /// work so it is unit-testable off Windows; the ConPTY
    /// layer feeds the result to CreateProcessW verbatim.
    pub fn windows_command_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.is_batch_program() {
            let mut inner = quote_windows_arg(&self.program);
            for arg in &self.args {
                inner.push(' ');
                inner.push_str(&quote_windows_arg(arg));
            }
            if !self.args_tail.trim().is_empty() {
                inner.push(' ');
                inner.push_str(self.args_tail.trim());
            }
            parts.push("cmd.exe".to_string());
            parts.push("/d".to_string());
            parts.push("/c".to_string());
            // A quoted program path needs one outer quote
            // pair for cmd /c to keep the inner quotes; an
            // unquoted path passes through plainly.
            if inner.starts_with('"') {
                parts.push(format!("\"{inner}\""));
            } else {
                parts.push(inner);
            }
        } else if self.is_powershell_program() {
            // -ExecutionPolicy Bypass: the shim is the
            // user's own installed script; the machine
            // policy must not silently block pi startup.
            // No -NoExit: when pi exits the session ends,
            // same as the .cmd shim.
            parts.push("powershell.exe".to_string());
            parts.push("-NoProfile".to_string());
            parts.push("-ExecutionPolicy".to_string());
            parts.push("Bypass".to_string());
            parts.push("-File".to_string());
            parts.push(quote_windows_arg(&self.program));
            for arg in &self.args {
                parts.push(quote_windows_arg(arg));
            }
            if !self.args_tail.trim().is_empty() {
                parts.push(self.args_tail.trim().to_string());
            }
        } else {
            parts.push(quote_windows_arg(&self.program));
            for arg in &self.args {
                parts.push(quote_windows_arg(arg));
            }
            if !self.args_tail.trim().is_empty() {
                parts.push(self.args_tail.trim().to_string());
            }
        }
        parts.join(" ")
    }
}

/// Quote one argument per CommandLineToArgvW rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"')
    {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat('\\').take(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.extend(std::iter::repeat('\\').take(backslashes * 2));
    out.push('"');
    out
}

/// A named way to start a session: pi, cmd, or a user custom
/// terminal/agent (`command + args + cwd + env`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    pub name: String,
    pub title: String,
    pub kind: SessionKind,
    /// Agent runtime for chats (`pi`); `shell` for terminals,
    /// matching the overview vocabulary in `synthesize_overview`.
    pub runtime: String,
    pub launch: LaunchSpec,
}

impl Preset {
    pub fn pi() -> Self {
        Self {
            name: "pi".into(),
            title: "pi".into(),
            kind: SessionKind::Chat,
            runtime: "pi".into(),
            launch: LaunchSpec::new("pi"),
        }
    }

    pub fn cmd() -> Self {
        Self {
            name: "cmd".into(),
            title: "cmd".into(),
            kind: SessionKind::Shell,
            runtime: "shell".into(),
            launch: LaunchSpec::new("cmd"),
        }
    }

    /// Custom terminal preset, e.g.
    /// `Preset::custom_terminal("init", "cmd", "/k init.bat")`.
    pub fn custom_terminal(
        name: impl Into<String>,
        command: impl Into<String>,
        args_tail: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let mut launch = LaunchSpec::new(command);
        launch.args_tail = args_tail.into();
        Self {
            title: name.clone(),
            name,
            kind: SessionKind::Shell,
            runtime: "shell".into(),
            launch,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("预设名不能为空".to_string());
        }
        self.launch.validate()
    }
}

// ----------------------------------------------------------------
// Ring buffer (snapshot replay)
// ----------------------------------------------------------------

/// Capped raw-VT replay buffer. Attach replays this as a
/// `format:"vt"` snapshot; truncation aligns to a nearby
/// newline when one is close and never splits a UTF-8
/// sequence (plan §3.6). Alt-screen correctness after
/// truncation relies on the attach-time resize redraw.
#[derive(Debug, Clone)]
pub struct RingBuffer {
    cap: usize,
    buf: VecDeque<u8>,
    truncated: bool,
}

impl RingBuffer {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), buf: VecDeque::new(), truncated: false }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend(data.iter().copied());
        if self.buf.len() <= self.cap {
            return;
        }
        let mut cut = self.buf.len() - self.cap;
        // Prefer starting just after a newline near the cut so
        // replay does not begin mid-line / mid-escape-sequence.
        let window_end = (cut + 1024).min(self.buf.len());
        if let Some(rel) =
            (cut..window_end).find(|&i| self.buf[i] == b'\n')
        {
            cut = rel + 1;
        }
        // Never start inside a UTF-8 multi-byte sequence.
        while cut < self.buf.len() && (0x80..=0xBF).contains(&self.buf[cut]) {
            cut += 1;
        }
        self.buf.drain(..cut);
        self.truncated = true;
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.truncated = false;
    }
}

// ----------------------------------------------------------------
// OSC 7501 program-status
// ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl OscState {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "error" => Some(Self::Error),
            _ => None, // "clear" is handled separately
        }
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Working | Self::Blocked)
    }
}

#[derive(Debug, Clone)]
struct OscRecord {
    // Retained for diagnostics / future per-app filtering;
    // acceptance is decided at apply() time.
    #[allow(dead_code)]
    app: String,
    state: OscState,
    /// `permission` / `question` / `auth` when blocked.
    kind: Option<String>,
}

/// Per-session OSC 7501 record table plus split-chunk tail.
/// Root records (no `id`) drive the session status; child
/// records count as background work. Unlike upstream's
/// Fixed("pi") filter, `app=pi-subagents` children are
/// accepted as background work for a pi session (#1556) --
/// but a pi-subagents *root* record never steals the root.
#[derive(Debug, Default)]
struct OscTracker {
    tail: Vec<u8>,
    root: Option<OscRecord>,
    children: BTreeMap<String, OscRecord>,
}

impl OscTracker {
    fn clear(&mut self) {
        self.tail.clear();
        self.root = None;
        self.children.clear();
    }

    fn active_children(&self) -> usize {
        self.children.values().filter(|r| r.state.is_active()).count()
    }

    /// Feed one PTY output chunk. `expected_app` is the
    /// session runtime for chats (`pi`); `None` for shells,
    /// where any program's report is accepted.
    fn feed(&mut self, data: &[u8], expected_app: Option<&str>) {
        let mut buf = std::mem::take(&mut self.tail);
        buf.extend_from_slice(data);
        let mut i = 0;
        while i + 7 <= buf.len() {
            if &buf[i..i + 7] != b"\x1b]7501;" {
                i += 1;
                continue;
            }
            let start = i + 7;
            let mut end = None;
            let mut j = start;
            while j < buf.len() && j - start <= OSC_BODY_CAP {
                if buf[j] == 0x07 {
                    end = Some((j, j + 1));
                    break;
                }
                if buf[j] == 0x1b
                    && j + 1 < buf.len()
                    && buf[j + 1] == b'\\'
                {
                    end = Some((j, j + 2));
                    break;
                }
                j += 1;
            }
            let Some((body_end, next)) = end else {
                // Incomplete (or over-long) sequence: keep a
                // bounded tail for the next chunk.
                if buf.len() - i <= OSC_BODY_CAP + 7 {
                    self.tail = buf[i..].to_vec();
                }
                return;
            };
            let body = String::from_utf8_lossy(&buf[start..body_end]);
            self.apply(&body, expected_app);
            i = next;
        }
        // Keep a possible split prefix of the marker as tail.
        let keep = (0..7.min(buf.len()))
            .rev()
            .find(|&n| n == 0 || buf.ends_with(&b"\x1b]7501;"[..n]))
            .unwrap_or(0);
        if keep > 0 {
            self.tail = buf[buf.len() - keep..].to_vec();
        }
    }

    fn apply(&mut self, body: &str, expected_app: Option<&str>) {
        if body == "?" {
            return; // probe query; the VT layer answers it
        }
        let (mut state, mut app, mut id, mut kind) =
            (None, None, None, None);
        for field in body.split(':') {
            if let Some((k, v)) = field.split_once('=') {
                match k {
                    // Same key repeated: last value wins (03 §5.1).
                    "state" => state = Some(v),
                    "app" => app = Some(v),
                    "id" => id = Some(v),
                    "kind" => kind = Some(v),
                    _ => {}
                }
            }
        }
        let Some(state) = state else { return };
        let id = id.filter(|s| !s.is_empty());
        if state == "clear" {
            match id {
                None => {
                    // Root clear: only from the expected app
                    // (or anonymous); a foreign clear must not
                    // wipe the main program's records.
                    let foreign = matches!(
                        (expected_app, app),
                        (Some(e), Some(a)) if a != e
                    );
                    if !foreign {
                        self.root = None;
                        self.children.clear();
                    }
                }
                Some(id) => {
                    if !child_app_accepted(expected_app, app) {
                        return;
                    }
                    let prefix = format!("{id}/");
                    self.children.retain(|k, _| {
                        k != id && !k.starts_with(&prefix)
                    });
                }
            }
            return;
        }
        let Some(state) = OscState::parse(state) else { return };
        let kind = kind
            .filter(|k| matches!(*k, "permission" | "question" | "auth"))
            .map(str::to_string);
        match id {
            None => {
                // Root: app must match the expected runtime
                // when both are known (pi-subagents root
                // records are ignored, never steal pi status).
                if let (Some(e), Some(a)) = (expected_app, app) {
                    if a != e {
                        return;
                    }
                }
                self.root = Some(OscRecord {
                    app: app
                        .or(expected_app)
                        .unwrap_or_default()
                        .to_string(),
                    state,
                    kind,
                });
            }
            Some(id) => {
                if !child_app_accepted(expected_app, app) {
                    return;
                }
                if !self.children.contains_key(id)
                    && self.children.len() >= OSC_RECORD_CAP
                {
                    // Evict an inactive record to make room;
                    // if all are active, drop the new one.
                    let victim = self
                        .children
                        .iter()
                        .find(|(_, r)| !r.state.is_active())
                        .map(|(k, _)| k.clone());
                    match victim {
                        Some(k) => {
                            self.children.remove(&k);
                        }
                        None => return,
                    }
                }
                self.children.insert(
                    id.to_string(),
                    OscRecord {
                        app: app
                            .or(expected_app)
                            .unwrap_or_default()
                            .to_string(),
                        state,
                        kind,
                    },
                );
            }
        }
    }
}

/// Child records are accepted from the expected app, from
/// `pi-subagents` (background subagents of a pi root), or
/// anonymously (app inherited from the root). Other foreign
/// children are dropped, as upstream does.
fn child_app_accepted(expected_app: Option<&str>, app: Option<&str>) -> bool {
    match (expected_app, app) {
        (Some(e), Some(a)) => a == e || a == "pi-subagents",
        _ => true,
    }
}

// ----------------------------------------------------------------
// Sessions
// ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Stopped,
    Running,
}

impl Lifecycle {
    pub fn as_str(&self) -> &'static str {
        match self {
            Lifecycle::Stopped => "stopped",
            Lifecycle::Running => "running",
        }
    }
}

/// Qt status vocabulary (`local.rs::map_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Working,
    NeedsYou,
    Idle,
    Stopped,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Working => "working",
            Status::NeedsYou => "needsYou",
            Status::Idle => "idle",
            Status::Stopped => "stopped",
        }
    }
}

#[derive(Debug)]
pub struct Session {
    id: String,
    title: String,
    kind: SessionKind,
    runtime: String,
    preset_name: String,
    launch: LaunchSpec,
    lifecycle: Lifecycle,
    archived: bool,
    cols: u64,
    rows: u64,
    ring: RingBuffer,
    seq: u64,
    osc: OscTracker,
    unread: bool,
    unread_since: i64,
    /// The user is looking at this session (open + markViewed
    /// and not yet closed); completions while viewed do not
    /// raise unread. Per-client viewed state is a transport
    /// concern the skeleton collapses to one flag.
    viewed: bool,
    attached: usize,
    exit_code: Option<i32>,
    /// Tag of the in-flight spawn (`startChat`/`startShell`/
    /// `resume`/`restart`) so a spawn failure errors with the
    /// tag the UI's pending-create table expects.
    spawn_tag: String,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn kind(&self) -> SessionKind {
        self.kind
    }
    pub fn runtime(&self) -> &str {
        &self.runtime
    }
    pub fn preset_name(&self) -> &str {
        &self.preset_name
    }
    pub fn launch(&self) -> &LaunchSpec {
        &self.launch
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn is_archived(&self) -> bool {
        self.archived
    }
    pub fn cols(&self) -> u64 {
        self.cols
    }
    pub fn rows(&self) -> u64 {
        self.rows
    }
    pub fn unread(&self) -> bool {
        self.unread
    }
    pub fn unread_since(&self) -> i64 {
        self.unread_since
    }
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }
    pub fn background_tasks(&self) -> usize {
        self.osc.active_children()
    }

    pub fn status(&self) -> Status {
        if self.lifecycle == Lifecycle::Stopped {
            return Status::Stopped;
        }
        if let Some(root) = &self.osc.root {
            if root.state == OscState::Blocked {
                return Status::NeedsYou;
            }
            if root.state == OscState::Working {
                return Status::Working;
            }
        }
        // Root idle/done but a child (e.g. pi-subagents) is
        // still working/blocked: the session is working.
        if self.osc.active_children() > 0 {
            return Status::Working;
        }
        Status::Idle
    }

    /// `approval` / `answer` / `unknown` while blocked,
    /// matching the delegate status event vocabulary.
    pub fn reason(&self) -> Option<&'static str> {
        let root = self.osc.root.as_ref()?;
        if root.state != OscState::Blocked {
            return None;
        }
        Some(match root.kind.as_deref() {
            Some("permission") => "approval",
            Some("question") => "answer",
            _ => "unknown",
        })
    }

    fn expected_app(&self) -> Option<&str> {
        match self.kind {
            SessionKind::Chat => Some(self.runtime.as_str()),
            SessionKind::Shell => None,
        }
    }
}

// ----------------------------------------------------------------
// Outcomes and effects
// ----------------------------------------------------------------

/// Side effects for the platform (PTY/transport) layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Spawn { session: String, launch: LaunchSpec, cols: u64, rows: u64 },
    Kill { session: String },
    Resize { session: String, cols: u64, rows: u64 },
    WriteInput { session: String, data: Vec<u8> },
}

/// Events to emit (rq JSON shapes) plus effects to perform.
/// Effects should be executed in order; events are already in
/// UI order (e.g. `result` before the follow-up `overview`,
/// matching the official-daemon path in `local.rs`).
#[derive(Debug, Default)]
pub struct Outcome {
    pub events: Vec<Value>,
    pub effects: Vec<Effect>,
}

impl Outcome {
    fn event(mut self, event: Value) -> Self {
        self.events.push(event);
        self
    }
}

// ----------------------------------------------------------------
// Session metadata persistence (snapshot / restore)
// ----------------------------------------------------------------

/// Durable session metadata: everything needed to list a
/// session after a daemon restart and to resume it by
/// re-running its launch spec. Deliberately excludes the
/// replay ring, OSC state, attach/viewed counts and exit
/// code -- a restored session is `stopped` with an empty
/// ring, resumable through the normal resume path. The
/// registry only converts to/from this shape; file paths
/// and IO live in the runtime layer
/// (`daemon_runtime`), so the registry stays testable
/// without a filesystem.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedSession {
    pub id: String,
    pub title: String,
    pub kind: SessionKind,
    pub runtime: String,
    pub preset_name: String,
    pub launch: LaunchSpec,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub unread_since: i64,
    #[serde(default = "default_cols")]
    pub cols: u64,
    #[serde(default = "default_rows")]
    pub rows: u64,
}

fn default_cols() -> u64 {
    80
}

fn default_rows() -> u64 {
    24
}

impl PersistedSession {
    /// A record is restorable only with a usable id and
    /// launch program; anything else is skipped on load
    /// (one bad row must not lose the rest).
    fn is_valid(&self) -> bool {
        !self.id.trim().is_empty() && self.launch.validate().is_ok()
    }
}

// ----------------------------------------------------------------
// Registry
// ----------------------------------------------------------------

/// One host's session registry. Multi-host is above this
/// layer: each host runs its own daemon/registry and the GUI
/// (or hub relay) routes by host id, exactly as today.
pub struct Registry {
    host: String,
    ring_cap: usize,
    presets: BTreeMap<String, Preset>,
    sessions: HashMap<String, Session>,
    /// Insertion order for overview tabs/sessions.
    order: Vec<String>,
    next_id: u64,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new("local")
    }
}

impl Registry {
    pub fn new(host: impl Into<String>) -> Self {
        let mut registry = Self {
            host: host.into(),
            ring_cap: DEFAULT_RING_CAP,
            presets: BTreeMap::new(),
            sessions: HashMap::new(),
            order: Vec::new(),
            next_id: 1,
        };
        let _ = registry.register_preset(Preset::pi());
        let _ = registry.register_preset(Preset::cmd());
        registry
    }

    pub fn with_ring_cap(mut self, cap: usize) -> Self {
        self.ring_cap = cap.max(1);
        self
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn register_preset(&mut self, preset: Preset) -> Result<(), String> {
        preset.validate()?;
        self.presets.insert(preset.name.clone(), preset);
        Ok(())
    }

    pub fn preset(&self, name: &str) -> Option<&Preset> {
        self.presets.get(name)
    }

    pub fn presets(&self) -> impl Iterator<Item = &Preset> {
        self.presets.values()
    }

    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.get(id)
    }

    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.order.iter().filter_map(|id| self.sessions.get(id))
    }

    /// Snapshot every session's durable metadata, in
    /// overview (insertion) order, for the runtime layer
    /// to persist. Running sessions snapshot too: after a
    /// daemon restart they come back stopped/resumable
    /// instead of vanishing from the list.
    pub fn persisted_sessions(&self) -> Vec<PersistedSession> {
        self.sessions()
            .map(|s| PersistedSession {
                id: s.id.clone(),
                title: s.title.clone(),
                kind: s.kind,
                runtime: s.runtime.clone(),
                preset_name: s.preset_name.clone(),
                launch: s.launch.clone(),
                archived: s.archived,
                unread: s.unread,
                unread_since: s.unread_since,
                cols: s.cols,
                rows: s.rows,
            })
            .collect()
    }

    /// Restore persisted sessions as stopped rows (empty
    /// ring, no OSC/attach/viewed state), resumable via
    /// [`Registry::resume_session`] re-running the stored
    /// launch spec. Invalid records and ids already in
    /// the registry are skipped; returns how many were
    /// restored. `next_id` is advanced past any restored
    /// `own-<n>` id so a later create cannot collide.
    pub fn restore_persisted(
        &mut self,
        records: impl IntoIterator<Item = PersistedSession>,
    ) -> usize {
        let mut restored = 0;
        for record in records {
            if !record.is_valid() || self.sessions.contains_key(&record.id) {
                continue;
            }
            if let Some(n) = record
                .id
                .strip_prefix("own-")
                .and_then(|n| n.parse::<u64>().ok())
            {
                self.next_id = self.next_id.max(n.saturating_add(1));
            }
            let title = if record.title.trim().is_empty() {
                if record.preset_name.trim().is_empty() {
                    record.runtime.clone()
                } else {
                    record.preset_name.clone()
                }
            } else {
                record.title
            };
            let session = Session {
                id: record.id.clone(),
                title,
                kind: record.kind,
                runtime: record.runtime,
                preset_name: record.preset_name,
                launch: record.launch,
                lifecycle: Lifecycle::Stopped,
                archived: record.archived,
                cols: clamp_cols(record.cols),
                rows: clamp_rows(record.rows),
                ring: RingBuffer::new(self.ring_cap),
                seq: 0,
                osc: OscTracker::default(),
                unread: record.unread,
                unread_since: if record.unread { record.unread_since } else { 0 },
                viewed: false,
                attached: 0,
                exit_code: None,
                spawn_tag: String::new(),
            };
            self.order.push(record.id.clone());
            self.sessions.insert(record.id, session);
            restored += 1;
        }
        restored
    }

    // ---- event constructors (existing rq shapes) ----

    fn error_event(&self, tag: &str, session: &str, message: &str) -> Value {
        json!({"event": "error", "host": self.host, "tag": tag,
               "session": session, "code": "local",
               "message": message})
    }

    fn result_event(&self, tag: &str, session: &str) -> Value {
        json!({"event": "result", "host": self.host, "tag": tag,
               "result": {"session": session}})
    }

    fn status_event(host: &str, session: &Session) -> Value {
        json!({"event": "status", "host": host,
               "session": session.id,
               "status": session.status().as_str(),
               "reason": session.reason(),
               "unread": session.unread})
    }

    /// Overview object, same shape as
    /// `local.rs::synthesize_overview`: sessions map + tabs,
    /// archived rows separate, projects/missions empty (own
    /// daemon has neither in P0). `preset` and
    /// `backgroundTasks` are additive extensions; existing
    /// consumers ignore unknown fields.
    pub fn overview(&self) -> Value {
        let mut sessions = Map::new();
        let mut tabs = Vec::new();
        let mut archived = Vec::new();
        for session in self.sessions() {
            if session.archived {
                archived.push(json!({
                    "session": session.id,
                    "title": session.title,
                    "runtime": session.runtime,
                    "cwd": session.launch.cwd,
                    "project": Value::Null,
                }));
                continue;
            }
            sessions.insert(
                session.id.clone(),
                json!({
                    "title": session.title,
                    "status": session.status().as_str(),
                    "kind": session.kind.as_str(),
                    "runtime": session.runtime,
                    "cwd": session.launch.cwd,
                    "unread": session.unread,
                    "unreadSince": session.unread_since,
                    "resumable":
                        session.lifecycle == Lifecycle::Stopped,
                    "forkable": false,
                    "preset": session.preset_name,
                    "backgroundTasks": session.background_tasks(),
                }),
            );
            tabs.push(json!({
                "id": session.id,
                "name": session.title,
                "project": Value::Null,
                "panes": {"session": session.id},
                "shells": [],
            }));
        }
        json!({
            "projects": [],
            "sessions": Value::Object(sessions),
            "tabs": tabs,
            "missions": [],
            "archived": archived,
        })
    }

    pub fn overview_event(&self) -> Value {
        json!({"event": "overview", "host": self.host,
               "overview": self.overview()})
    }

    /// Companion `catalog` result, official shape
    /// (upstream `companion/actions.rs::Catalog`):
    /// roles/runtimes/accounts/activeAccount/crews/
    /// projects/recentFolders. Own daemon has no
    /// roles/accounts/crews/projects, so those are empty;
    /// runtimes are the registered presets (pi, cmd, plus
    /// any custom preset), name = runtime for chats (the
    /// `startChat.runtime` value) and preset name for
    /// shells, deduped by name. `available` is the
    /// caller's program-resolution probe (the registry is
    /// platform-free); `enabled` is always true -- the
    /// own daemon has no host-side enable setting yet
    /// (GUI agent toggles are client-local QSettings and
    /// do not reach the daemon), so claiming a disabled
    /// state here would be invented.
    pub fn catalog(&self, available: impl Fn(&Preset) -> bool) -> Value {
        let mut seen = std::collections::BTreeSet::new();
        let mut runtimes = Vec::new();
        for preset in self.presets.values() {
            let name = match preset.kind {
                SessionKind::Chat => preset.runtime.clone(),
                SessionKind::Shell => preset.name.clone(),
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            runtimes.push(json!({
                "name": name,
                "label": preset.title,
                "available": available(preset),
                "enabled": true,
                "nativeFork": false,
                "defaultModel": Value::Null,
                "defaultEffort": Value::Null,
                "models": [],
                "efforts": [],
                "speeds": [],
            }));
        }
        json!({
            "roles": [],
            "runtimes": runtimes,
            "accounts": [],
            "activeAccount": "",
            "crews": [],
            "projects": [],
            "recentFolders": [],
        })
    }

    /// Attach snapshot: ring replay as `format:"vt"`, which
    /// the terminal widget already consumes via
    /// reset+feed. Controller is always `you` -- an own
    /// session has no foreign viewport controller in P0, so
    /// the take-control banner never appears.
    pub fn snapshot_event(&self, id: &str) -> Option<Value> {
        let session = self.sessions.get(id)?;
        Some(json!({
            "event": "snapshot", "host": self.host,
            "session": session.id, "seq": session.seq,
            "cols": session.cols, "rows": session.rows,
            "format": "vt", "unavailable": false,
            "unfinishedLen": 0, "precedingChar": "",
            "controller": {"kind": "you"},
            "data": B64.encode(session.ring.bytes()),
        }))
    }

    // ---- session creation ----

    /// Create a stopped session from a preset. JSON
    /// `createChat`/`createShell` additionally start it.
    pub fn create_session(
        &mut self,
        preset: &Preset,
        title: Option<&str>,
        cols: u64,
        rows: u64,
    ) -> Result<String, String> {
        let id = format!("own-{}", self.next_id);
        self.next_id += 1;
        self.create_session_with_id(id, preset, title, cols, rows)
    }

    /// Caller-chosen id (hub/iOS mapping, tests). Ids must be
    /// unique within the registry.
    pub fn create_session_with_id(
        &mut self,
        id: String,
        preset: &Preset,
        title: Option<&str>,
        cols: u64,
        rows: u64,
    ) -> Result<String, String> {
        preset.validate()?;
        if id.is_empty() || self.sessions.contains_key(&id) {
            return Err(format!("会话 id 无效或已存在：{id}"));
        }
        let session = Session {
            title: title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&preset.title)
                .to_string(),
            id: id.clone(),
            kind: preset.kind,
            runtime: preset.runtime.clone(),
            preset_name: preset.name.clone(),
            launch: preset.launch.clone(),
            lifecycle: Lifecycle::Stopped,
            archived: false,
            cols: clamp_cols(cols),
            rows: clamp_rows(rows),
            ring: RingBuffer::new(self.ring_cap),
            seq: 0,
            osc: OscTracker::default(),
            unread: false,
            unread_since: 0,
            viewed: false,
            attached: 0,
            exit_code: None,
            spawn_tag: String::new(),
        };
        self.sessions.insert(id.clone(), session);
        self.order.push(id.clone());
        Ok(id)
    }

    /// Mark running and ask the platform layer to spawn.
    /// Optimistic: if the spawn fails, the platform layer
    /// reports back through [`Registry::spawn_failed`].
    fn start(&mut self, id: &str, tag: &str) -> Outcome {
        let mut outcome = Outcome::default();
        if let Some(session) = self.sessions.get_mut(id) {
            session.lifecycle = Lifecycle::Running;
            session.exit_code = None;
            session.spawn_tag = tag.to_string();
            outcome.effects.push(Effect::Spawn {
                session: id.to_string(),
                launch: session.launch.clone(),
                cols: session.cols,
                rows: session.rows,
            });
        }
        outcome
    }

    /// Platform layer could not spawn the process.
    pub fn spawn_failed(&mut self, id: &str, message: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let tag = match self.sessions.get_mut(id) {
            Some(session) => {
                session.lifecycle = Lifecycle::Stopped;
                session.osc.clear();
                if session.spawn_tag.is_empty() {
                    "command".to_string()
                } else {
                    session.spawn_tag.clone()
                }
            }
            None => return outcome,
        };
        outcome.events.push(self.error_event(&tag, id, message));
        outcome.events.push(self.overview_event());
        outcome
    }

    // ---- PTY feedback ----

    pub fn push_output(&mut self, id: &str, data: &[u8]) -> Outcome {
        self.push_output_at(id, data, now_ms())
    }

    /// Feed PTY output: append to the replay ring, scan OSC
    /// 7501 (attached or not), emit `output` only when a
    /// client is attached, and emit `status` + `overview` on
    /// status/unread transitions. Completion (working ->
    /// idle, including a background child finishing) and
    /// blocked raise unread unless the user is viewing.
    pub fn push_output_at(
        &mut self,
        id: &str,
        data: &[u8],
        now_ms: i64,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        let host = self.host.clone();
        let Some(session) = self.sessions.get_mut(id) else {
            return outcome;
        };
        let before = (session.status(), session.unread);
        session.ring.push(data);
        session.seq += 1;
        let expected = session.expected_app().map(str::to_string);
        session.osc.feed(data, expected.as_deref());
        let after_status = session.status();
        match (before.0, after_status) {
            (Status::Working, Status::Idle)
            | (_, Status::NeedsYou)
                if before.0 != after_status && !session.viewed =>
            {
                session.unread = true;
                session.unread_since = now_ms;
            }
            (_, Status::Working) if before.0 != Status::Working => {
                // A new turn supersedes a stale unread.
                session.unread = false;
                session.unread_since = 0;
            }
            _ => {}
        }
        if session.attached > 0 {
            outcome.events.push(json!({
                "event": "output", "host": host,
                "session": id, "seq": session.seq,
                "data": B64.encode(data),
            }));
        }
        let after = (session.status(), session.unread);
        if after != before {
            outcome.events.push(Self::status_event(&host, session));
            outcome.events.push(self.overview_event());
        }
        outcome
    }

    /// PTY process exited (or was killed and reaped).
    pub fn on_exit(
        &mut self,
        id: &str,
        exit_code: Option<i32>,
    ) -> Outcome {
        self.on_exit_at(id, exit_code, now_ms())
    }

    pub fn on_exit_at(
        &mut self,
        id: &str,
        exit_code: Option<i32>,
        now_ms: i64,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        let was_running = match self.sessions.get_mut(id) {
            Some(session) => {
                let was_running =
                    session.lifecycle == Lifecycle::Running;
                if was_running
                    && !session.viewed
                    && (session.status() == Status::Working
                        || exit_code.is_some_and(|c| c != 0))
                {
                    session.unread = true;
                    session.unread_since = now_ms;
                }
                session.lifecycle = Lifecycle::Stopped;
                session.exit_code = exit_code;
                session.osc.clear();
                was_running
            }
            None => return outcome,
        };
        if was_running {
            outcome.events.push(json!({
                "event": "closed", "host": self.host,
                "session": id, "reason": "会话已停止",
            }));
        }
        outcome.events.push(self.overview_event());
        outcome
    }

    // ---- lifecycle operations (also reachable via JSON) ----

    pub fn stop_session(&mut self, id: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(session) = self.sessions.get_mut(id) else {
            return outcome
                .event(self.error_event("stop", id, "会话不存在"));
        };
        if session.lifecycle == Lifecycle::Running {
            outcome.effects.push(Effect::Kill { session: id.into() });
            session.lifecycle = Lifecycle::Stopped;
            session.osc.clear();
            outcome.events.push(json!({
                "event": "closed", "host": self.host,
                "session": id, "reason": "会话已停止",
            }));
        }
        outcome.events.push(self.result_event("stop", id));
        outcome.events.push(self.overview_event());
        outcome
    }

    pub fn resume_session(
        &mut self,
        id: &str,
        cols: u64,
        rows: u64,
    ) -> Outcome {
        let Some(session) = self.sessions.get(id) else {
            return Outcome::default()
                .event(self.error_event("resume", id, "会话不存在"));
        };
        if session.archived {
            return Outcome::default().event(self.error_event(
                "resume",
                id,
                "会话已归档，请先恢复归档",
            ));
        }
        if session.lifecycle == Lifecycle::Running {
            return Outcome::default().event(self.error_event(
                "resume",
                id,
                "会话正在运行",
            ));
        }
        self.restart_inner(id, cols, rows, "resume", false)
    }

    pub fn restart_session(
        &mut self,
        id: &str,
        cols: u64,
        rows: u64,
    ) -> Outcome {
        let Some(session) = self.sessions.get(id) else {
            return Outcome::default()
                .event(self.error_event("restart", id, "会话不存在"));
        };
        if session.archived {
            return Outcome::default().event(self.error_event(
                "restart",
                id,
                "会话已归档，请先恢复归档",
            ));
        }
        let kill_first = session.lifecycle == Lifecycle::Running;
        self.restart_inner(id, cols, rows, "restart", kill_first)
    }

    fn restart_inner(
        &mut self,
        id: &str,
        cols: u64,
        rows: u64,
        tag: &str,
        kill_first: bool,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        if kill_first {
            outcome.effects.push(Effect::Kill { session: id.into() });
        }
        if let Some(session) = self.sessions.get_mut(id) {
            session.cols = clamp_cols(cols);
            session.rows = clamp_rows(rows);
            session.ring.clear();
            session.osc.clear();
            session.unread = false;
            session.unread_since = 0;
        }
        let mut started = self.start(id, tag);
        outcome.effects.append(&mut started.effects);
        outcome.events.push(self.result_event(tag, id));
        outcome.events.push(self.overview_event());
        outcome
    }

    pub fn rename_session(&mut self, id: &str, title: &str) -> Outcome {
        let title = title.trim();
        if title.is_empty() {
            return Outcome::default().event(self.error_event(
                "rename",
                id,
                "会话名不能为空",
            ));
        }
        match self.sessions.get_mut(id) {
            Some(session) => session.title = title.to_string(),
            None => {
                return Outcome::default()
                    .event(self.error_event("rename", id, "会话不存在"));
            }
        }
        Outcome::default()
            .event(self.result_event("rename", id))
            .event(self.overview_event())
    }

    /// Archive: stop if running, leave sessions/tabs, appear
    /// in `archived[]`. The launch spec is retained so
    /// unarchive + resume restarts the same preset/cwd/env;
    /// the replay ring is dropped to bound memory.
    pub fn archive_session(&mut self, id: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(session) = self.sessions.get_mut(id) else {
            return outcome
                .event(self.error_event("archive", id, "会话不存在"));
        };
        if session.lifecycle == Lifecycle::Running {
            outcome.effects.push(Effect::Kill { session: id.into() });
        }
        session.lifecycle = Lifecycle::Stopped;
        session.archived = true;
        session.attached = 0;
        session.viewed = false;
        session.osc.clear();
        session.ring.clear();
        outcome.events.push(self.result_event("archive", id));
        outcome.events.push(self.overview_event());
        outcome
    }

    pub fn unarchive_session(&mut self, id: &str) -> Outcome {
        match self.sessions.get_mut(id) {
            Some(session) if session.archived => {
                session.archived = false;
                session.lifecycle = Lifecycle::Stopped;
            }
            Some(_) => {
                return Outcome::default().event(self.error_event(
                    "unarchive",
                    id,
                    "会话未归档",
                ));
            }
            None => {
                return Outcome::default().event(self.error_event(
                    "unarchive",
                    id,
                    "会话不存在",
                ));
            }
        }
        Outcome::default()
            .event(self.result_event("unarchive", id))
            .event(self.overview_event())
    }

    pub fn delete_archived_session(&mut self, id: &str) -> Outcome {
        match self.sessions.get(id) {
            Some(session) if session.archived => {}
            Some(_) => {
                return Outcome::default().event(self.error_event(
                    "deleteArchived",
                    id,
                    "只能删除已归档会话",
                ));
            }
            None => {
                return Outcome::default().event(self.error_event(
                    "deleteArchived",
                    id,
                    "会话不存在",
                ));
            }
        }
        self.sessions.remove(id);
        self.order.retain(|s| s != id);
        Outcome::default()
            .event(self.result_event("deleteArchived", id))
            .event(self.overview_event())
    }

    /// Remove a session row entirely (shell `deleteChat`
    /// semantics: terminals close instead of archiving).
    pub fn delete_session(&mut self, id: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(session) = self.sessions.remove(id) else {
            return outcome
                .event(self.error_event("archive", id, "会话不存在"));
        };
        self.order.retain(|s| s != id);
        if session.lifecycle == Lifecycle::Running {
            outcome.effects.push(Effect::Kill { session: id.into() });
            outcome.events.push(json!({
                "event": "closed", "host": self.host,
                "session": id, "reason": "会话已停止",
            }));
        }
        outcome.events.push(self.result_event("archive", id));
        outcome.events.push(self.overview_event());
        outcome
    }

    pub fn mark_viewed(&mut self, id: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let host = self.host.clone();
        if let Some(session) = self.sessions.get_mut(id) {
            session.viewed = true;
            if session.unread {
                session.unread = false;
                session.unread_since = 0;
                outcome.events.push(Self::status_event(&host, session));
                outcome.events.push(self.overview_event());
            }
        }
        outcome
    }

    // ---- JSON command dispatch ----

    /// Handle one rq JSON command for this host. Unknown or
    /// unsupported commands produce the existing `error`
    /// event shape; nothing here panics on malformed input.
    pub fn handle_command(&mut self, cmd: &Value) -> Outcome {
        let name = cmd["cmd"].as_str().unwrap_or("");
        let host = cmd["host"].as_str().unwrap_or("");
        if !host.is_empty() && host != self.host {
            return Outcome::default().event(json!({
                "event": "error", "host": host, "tag": "command",
                "session": "", "code": "unknownHost",
                "message": format!("未知主机：{host}"),
            }));
        }
        let session = cmd["session"].as_str().unwrap_or("");
        let cols = cmd["cols"].as_u64().unwrap_or(80);
        let rows = cmd["rows"].as_u64().unwrap_or(24);
        match name {
            "createChat" => self.create_from_command(cmd, SessionKind::Chat),
            "createShell" => {
                self.create_from_command(cmd, SessionKind::Shell)
            }
            "openSession" => {
                let Some(s) = self.sessions.get_mut(session) else {
                    return Outcome::default().event(self.error_event(
                        "attach",
                        session,
                        "会话不存在",
                    ));
                };
                s.attached += 1;
                s.cols = clamp_cols(cols);
                s.rows = clamp_rows(rows);
                // Attach != viewed; UI sends markViewed on focus.
                match self.snapshot_event(session) {
                    Some(snapshot) => Outcome::default().event(snapshot),
                    None => Outcome::default(),
                }
            }
            "closeSession" => {
                if let Some(s) = self.sessions.get_mut(session) {
                    s.attached = s.attached.saturating_sub(1);
                    if s.attached == 0 {
                        s.viewed = false;
                    }
                }
                Outcome::default()
            }
            "resize" | "takeControl" => {
                let mut outcome = Outcome::default();
                let Some(s) = self.sessions.get_mut(session) else {
                    return outcome;
                };
                s.cols = clamp_cols(cols);
                s.rows = clamp_rows(rows);
                if s.lifecycle == Lifecycle::Running {
                    outcome.effects.push(Effect::Resize {
                        session: session.into(),
                        cols: s.cols,
                        rows: s.rows,
                    });
                }
                outcome.events.push(json!({
                    "event": "resized", "host": self.host,
                    "session": session, "cols": s.cols,
                    "rows": s.rows,
                    "controller": {"kind": "you"},
                }));
                outcome
            }
            "input" => {
                // Legacy JSON input (base64); the raw rq_input
                // path reaches the platform layer directly.
                // Input to a stopped/unknown session is dropped
                // silently -- erroring per keystroke is worse.
                let mut outcome = Outcome::default();
                let running = self
                    .sessions
                    .get(session)
                    .is_some_and(|s| s.lifecycle == Lifecycle::Running);
                if running {
                    if let Some(data) = cmd["data"]
                        .as_str()
                        .and_then(|d| B64.decode(d).ok())
                    {
                        if !data.is_empty() {
                            outcome.effects.push(Effect::WriteInput {
                                session: session.into(),
                                data,
                            });
                        }
                    }
                }
                outcome
            }
            "stopSession" => self.stop_session(session),
            "resumeSession" => self.resume_session(session, cols, rows),
            "restartSession" => {
                self.restart_session(session, cols, rows)
            }
            "deleteChat" => {
                // Chats archive; shells close (row removed),
                // matching the official-daemon path.
                let kind = cmd["kind"].as_str().map(str::to_string).or_else(|| {
                    self.sessions
                        .get(session)
                        .map(|s| s.kind.as_str().to_string())
                });
                if kind.as_deref() == Some("shell") {
                    self.delete_session(session)
                } else {
                    self.archive_session(session)
                }
            }
            "archiveSession" => self.archive_session(session),
            "unarchiveSession" => self.unarchive_session(session),
            "deleteArchivedSession" | "deleteArchived" => {
                self.delete_archived_session(session)
            }
            "renameChat" | "renameSession" => {
                // Header shape is renameChat{host,tab,name};
                // our tab id is the session id.
                let target = if session.is_empty() {
                    cmd["tab"].as_str().unwrap_or("")
                } else {
                    session
                };
                let title = cmd["name"]
                    .as_str()
                    .or_else(|| cmd["title"].as_str())
                    .unwrap_or("");
                self.rename_session(target, title)
            }
            "markViewed" => self.mark_viewed(session),
            "forkSession" => Outcome::default().event(self.error_event(
                "fork",
                session,
                "自有 daemon 暂不支持派生会话",
            )),
            "refreshNodes" => {
                Outcome::default().event(self.overview_event())
            }
            // Owned by layers above the registry (theme sync,
            // local-node toggle): accepted, no session effect.
            "setLocalPalette" | "setLocalEnabled" => Outcome::default(),
            "connect" | "pair" | "unpair" | "fetchCatalog" => {
                Outcome::default().event(self.error_event(
                    "command",
                    session,
                    "该操作由连接层处理，自有 daemon 会话表不支持",
                ))
            }
            other => Outcome::default().event(json!({
                "event": "error", "host": self.host,
                "tag": "command", "session": session,
                "code": "unknownCommand",
                "message": format!("未知命令：{other}"),
            })),
        }
    }

    /// `createChat` / `createShell` with the plan §3.4 launch
    /// spec fields: `program` (or `command`), `args` (array
    /// or raw tail string), `cwd`, `env` (string object),
    /// `label`, plus `preset` to start from a registered
    /// preset and override fields. Without `program`, chats
    /// fall back to the runtime's preset/program and shells
    /// to `cmd`.
    fn create_from_command(
        &mut self,
        cmd: &Value,
        kind: SessionKind,
    ) -> Outcome {
        let tag = match kind {
            SessionKind::Chat => "startChat",
            SessionKind::Shell => "startShell",
        };
        let preset = match self.preset_from_command(cmd, kind) {
            Ok(preset) => preset,
            Err(message) => {
                return Outcome::default()
                    .event(self.error_event(tag, "", &message));
            }
        };
        let cols = cmd["cols"].as_u64().unwrap_or(80);
        let rows = cmd["rows"].as_u64().unwrap_or(24);
        let title = cmd["label"]
            .as_str()
            .or_else(|| cmd["title"].as_str())
            .or_else(|| cmd["name"].as_str());
        let id = match self.create_session(&preset, title, cols, rows) {
            Ok(id) => id,
            Err(message) => {
                return Outcome::default()
                    .event(self.error_event(tag, "", &message));
            }
        };
        let mut outcome = self.start(&id, tag);
        outcome.events.push(self.result_event(tag, &id));
        outcome.events.push(self.overview_event());
        outcome
    }

    fn preset_from_command(
        &self,
        cmd: &Value,
        kind: SessionKind,
    ) -> Result<Preset, String> {
        let runtime = match kind {
            SessionKind::Chat => cmd["runtime"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("pi")
                .to_string(),
            SessionKind::Shell => "shell".to_string(),
        };
        // Base preset: explicit `preset`, else a registered
        // preset named by the runtime (chat) or by
        // label/name/command (shell custom terminal), else a
        // bare program preset.
        let base_name = cmd["preset"].as_str().map(str::to_string).or_else(|| {
            match kind {
                SessionKind::Chat => Some(runtime.clone()),
                SessionKind::Shell => ["label", "name", "command"]
                    .iter()
                    .filter_map(|k| cmd[*k].as_str())
                    .find(|n| self.presets.contains_key(*n))
                    .map(str::to_string),
            }
        });
        let mut preset = base_name
            .as_deref()
            .and_then(|n| self.presets.get(n))
            .cloned()
            .unwrap_or_else(|| Preset {
                name: match kind {
                    SessionKind::Chat => runtime.clone(),
                    SessionKind::Shell => "cmd".to_string(),
                },
                title: match kind {
                    SessionKind::Chat => runtime.clone(),
                    SessionKind::Shell => "cmd".to_string(),
                },
                kind,
                runtime: runtime.clone(),
                launch: LaunchSpec::new(match kind {
                    SessionKind::Chat => runtime.as_str(),
                    SessionKind::Shell => "cmd",
                }),
            });
        preset.kind = kind;
        preset.runtime = runtime;
        if let Some(program) = cmd["program"]
            .as_str()
            .or_else(|| cmd["command"].as_str())
            .filter(|s| !s.is_empty())
        {
            // `command` naming a registered preset was already
            // resolved as the base; only treat it as a program
            // when it is not that preset's name.
            if cmd["program"].is_string()
                || !self.presets.contains_key(program)
            {
                preset.launch.program = program.to_string();
            }
        }
        match &cmd["args"] {
            Value::Array(items) => {
                let mut args = Vec::new();
                for item in items {
                    match item.as_str() {
                        Some(s) => args.push(s.to_string()),
                        None => {
                            return Err(
                                "args 数组必须是字符串数组".to_string()
                            );
                        }
                    }
                }
                preset.launch.args = args;
                preset.launch.args_tail.clear();
            }
            Value::String(tail) => {
                preset.launch.args.clear();
                preset.launch.args_tail = tail.clone();
            }
            Value::Null => {}
            _ => return Err("args 必须是数组或字符串".to_string()),
        }
        if let Some(cwd) =
            cmd["cwd"].as_str().filter(|s| !s.is_empty())
        {
            preset.launch.cwd = Some(cwd.to_string());
        }
        match &cmd["env"] {
            Value::Object(map) => {
                for (k, v) in map {
                    match v.as_str() {
                        Some(s) => {
                            preset.launch.env.insert(k.clone(), s.into());
                        }
                        None => {
                            return Err(
                                "env 必须是字符串对象".to_string()
                            );
                        }
                    }
                }
            }
            Value::Null => {}
            _ => return Err("env 必须是字符串对象".to_string()),
        }
        preset.validate()?;
        Ok(preset)
    }
}

fn clamp_cols(cols: u64) -> u64 {
    cols.clamp(20, 512)
}

fn clamp_rows(rows: u64) -> u64 {
    rows.clamp(8, 256)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ----------------------------------------------------------------
// Tests
// ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn create_pi(reg: &mut Registry) -> (String, Outcome) {
        let outcome = reg.handle_command(&json!({
            "cmd": "createChat", "host": "local", "runtime": "pi",
            "cols": 100, "rows": 30,
        }));
        let id = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        (id, outcome)
    }

    fn event_names(outcome: &Outcome) -> Vec<&str> {
        outcome
            .events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn builtin_and_custom_presets() {
        let mut reg = Registry::default();
        assert_eq!(reg.preset("pi").unwrap().launch.program, "pi");
        assert_eq!(reg.preset("cmd").unwrap().launch.program, "cmd");
        // Boss's custom terminal: literal `cmd /k init.bat`.
        let mut preset =
            Preset::custom_terminal("init", "cmd", "/k init.bat");
        preset.launch.cwd = Some("D:\\Code".into());
        preset.launch.env.insert("FOO".into(), "bar".into());
        reg.register_preset(preset).unwrap();
        let stored = reg.preset("init").unwrap();
        assert_eq!(stored.launch.windows_command_line(), "cmd /k init.bat");
        assert_eq!(stored.launch.cwd.as_deref(), Some("D:\\Code"));
        assert_eq!(stored.launch.env["FOO"], "bar");
        assert!(reg
            .register_preset(Preset::custom_terminal("", "cmd", ""))
            .is_err());
        assert!(reg
            .register_preset(Preset::custom_terminal("x", " ", ""))
            .is_err());
    }

    #[test]
    fn catalog_official_shape_presets_and_dedupe() {
        let mut reg = Registry::default();
        reg.register_preset(Preset::custom_terminal(
            "init", "cmd", "/k init.bat",
        ))
        .unwrap();
        // A second chat preset on the pi runtime dedupes
        // by runtime name (startChat addresses runtimes).
        let mut pi2 = Preset::pi();
        pi2.name = "pi-work".into();
        pi2.title = "pi work".into();
        reg.register_preset(pi2).unwrap();
        let catalog = reg.catalog(|preset| preset.name != "pi");
        assert_eq!(catalog["roles"], json!([]));
        assert_eq!(catalog["activeAccount"], json!(""));
        let runtimes = catalog["runtimes"].as_array().unwrap();
        let names: Vec<&str> = runtimes
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["cmd", "init", "pi"]);
        let pi = &runtimes[2];
        assert_eq!(pi["label"], json!("pi"));
        assert_eq!(pi["available"], json!(false));
        assert_eq!(pi["enabled"], json!(true));
        assert_eq!(pi["nativeFork"], json!(false));
        assert_eq!(pi["defaultModel"], Value::Null);
        assert_eq!(pi["models"], json!([]));
        assert_eq!(runtimes[1]["available"], json!(true));
    }

    #[test]
    fn windows_command_line_quoting_and_batch_wrap() {
        let mut spec = LaunchSpec::new("C:\\tools\\pi.cmd");
        spec.args = vec!["--model".into(), "a b".into()];
        assert!(spec.is_batch_program());
        assert_eq!(
            spec.windows_command_line(),
            "cmd.exe /d /c C:\\tools\\pi.cmd --model \"a b\""
        );
        // Spaced batch path: outer quote pair for cmd /c.
        let spec = LaunchSpec::new("C:\\Program Files\\pi.cmd");
        assert_eq!(
            spec.windows_command_line(),
            "cmd.exe /d /c \"\"C:\\Program Files\\pi.cmd\"\""
        );
        let mut spec = LaunchSpec::new("C:\\Program Files\\pi.exe");
        spec.args = vec!["say \"hi\"".into(), "trail\\".into()];
        assert_eq!(
            spec.windows_command_line(),
            "\"C:\\Program Files\\pi.exe\" \"say \\\"hi\\\"\" trail\\"
        );
        assert_eq!(quote_windows_arg(""), "\"\"");
        // .ps1 shim (PATHEXT=.PS1, boss's pi): powershell
        // -File wrapper, never a bare CreateProcess (193).
        let mut spec =
            LaunchSpec::new("C:\\Users\\kizi\\.pi\\agent\\bin\\pi.ps1");
        spec.args = vec!["--model".into(), "a b".into()];
        assert!(spec.is_powershell_program());
        assert_eq!(
            spec.windows_command_line(),
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \
             C:\\Users\\kizi\\.pi\\agent\\bin\\pi.ps1 --model \"a b\""
        );
        let spec = LaunchSpec::new("C:\\Program Files\\pi.PS1");
        assert_eq!(
            spec.windows_command_line(),
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \
             \"C:\\Program Files\\pi.PS1\""
        );
    }

    #[test]
    fn create_chat_result_overview_and_spawn_effect() {
        let mut reg = Registry::default();
        let outcome = reg.handle_command(&json!({
            "cmd": "createChat", "host": "local", "runtime": "pi",
            "program": "C:\\tools\\pi.cmd", "cwd": "D:\\Code",
            "env": {"PI_HOME": "D:\\pi"}, "cols": 100, "rows": 30,
        }));
        assert_eq!(event_names(&outcome), ["result", "overview"]);
        assert_eq!(outcome.events[0]["tag"], "startChat");
        let id = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        match &outcome.effects[..] {
            [Effect::Spawn { session, launch, cols, rows }] => {
                assert_eq!(session, &id);
                assert_eq!(launch.program, "C:\\tools\\pi.cmd");
                assert_eq!(launch.cwd.as_deref(), Some("D:\\Code"));
                assert_eq!(launch.env["PI_HOME"], "D:\\pi");
                assert_eq!((*cols, *rows), (100, 30));
            }
            other => panic!("unexpected effects: {other:?}"),
        }
        let overview = &outcome.events[1]["overview"];
        let row = &overview["sessions"][&id];
        assert_eq!(row["title"], "pi");
        assert_eq!(row["status"], "idle");
        assert_eq!(row["kind"], "chat");
        assert_eq!(row["runtime"], "pi");
        assert_eq!(row["cwd"], "D:\\Code");
        assert_eq!(row["unread"], false);
        assert_eq!(row["unreadSince"], 0);
        assert_eq!(row["resumable"], false);
        assert_eq!(row["forkable"], false);
        assert_eq!(overview["tabs"][0]["id"], id);
        assert_eq!(overview["tabs"][0]["panes"]["session"], id);
        assert_eq!(overview["projects"], json!([]));
        assert_eq!(overview["missions"], json!([]));
        assert_eq!(overview["archived"], json!([]));
        assert_eq!(
            reg.session(&id).unwrap().lifecycle(),
            Lifecycle::Running
        );
    }

    #[test]
    fn create_shell_custom_args_tail_and_label() {
        let mut reg = Registry::default();
        let outcome = reg.handle_command(&json!({
            "cmd": "createShell", "host": "local",
            "program": "cmd", "args": "/k init.bat",
            "label": "init", "cwd": "D:\\Code",
            "cols": 80, "rows": 24,
        }));
        assert_eq!(outcome.events[0]["tag"], "startShell");
        let id = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        let session = reg.session(&id).unwrap();
        assert_eq!(session.title(), "init");
        assert_eq!(session.kind(), SessionKind::Shell);
        assert_eq!(
            session.launch().windows_command_line(),
            "cmd /k init.bat"
        );
        // Structured args form also works.
        let outcome = reg.handle_command(&json!({
            "cmd": "createShell", "host": "local",
            "program": "cmd", "args": ["/k", "init.bat"],
        }));
        let id2 = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            reg.session(&id2).unwrap().launch().args,
            [" /k".trim(), "init.bat"]
        );
        // Malformed env is an error event, not a panic.
        let outcome = reg.handle_command(&json!({
            "cmd": "createShell", "host": "local",
            "program": "cmd", "env": {"X": 1},
        }));
        assert_eq!(outcome.events[0]["event"], "error");
        assert_eq!(outcome.events[0]["tag"], "startShell");
    }

    #[test]
    fn ring_buffer_cap_utf8_and_newline_alignment() {
        let mut ring = RingBuffer::new(16);
        ring.push(b"hello world, this is long");
        assert!(ring.len() <= 16);
        assert!(ring.truncated());
        // Cut lands inside a multi-byte char: replay must not
        // start with a continuation byte.
        let mut ring = RingBuffer::new(8);
        ring.push("aaaaaa\u{4e2d}\u{6587}bb".as_bytes());
        let bytes = ring.bytes();
        assert!(bytes.len() <= 8);
        assert!(!(0x80..=0xBF).contains(&bytes[0]));
        assert!(String::from_utf8(bytes).is_ok());
        // Nearby newline: replay starts at a line boundary.
        let mut ring = RingBuffer::new(10);
        ring.push(b"0123456789\nabcdefghij");
        assert_eq!(ring.bytes(), b"abcdefghij");
        ring.clear();
        assert!(ring.is_empty() && !ring.truncated());
    }

    #[test]
    fn snapshot_replay_and_output_only_when_attached() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        // Detached output: ring + scan still happen, no
        // output event is emitted.
        let outcome = reg.push_output(&id, b"hello\r\n");
        assert!(outcome.events.is_empty());
        let outcome = reg.handle_command(&json!({
            "cmd": "openSession", "host": "local",
            "session": id, "cols": 90, "rows": 28,
        }));
        let snapshot = &outcome.events[0];
        assert_eq!(snapshot["event"], "snapshot");
        assert_eq!(snapshot["format"], "vt");
        assert_eq!(snapshot["unavailable"], false);
        assert_eq!(snapshot["unfinishedLen"], 0);
        assert_eq!(snapshot["controller"], json!({"kind": "you"}));
        assert_eq!((snapshot["cols"].as_u64(), snapshot["rows"].as_u64()),
                   (Some(90), Some(28)));
        assert_eq!(
            B64.decode(snapshot["data"].as_str().unwrap()).unwrap(),
            b"hello\r\n"
        );
        // Attached output flows with seq + base64 data.
        let outcome = reg.push_output(&id, b"world");
        assert_eq!(event_names(&outcome), ["output"]);
        assert_eq!(outcome.events[0]["host"], "local");
        assert_eq!(outcome.events[0]["session"], id);
        assert_eq!(
            B64.decode(outcome.events[0]["data"].as_str().unwrap())
                .unwrap(),
            b"world"
        );
        // After detach, output events stop again.
        reg.handle_command(&json!({
            "cmd": "closeSession", "host": "local", "session": id,
        }));
        assert!(reg.push_output(&id, b"more").events.is_empty());
    }

    #[test]
    fn osc_root_working_idle_unread_and_mark_viewed() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=working:app=pi\x1b\\",
            1000,
        );
        assert_eq!(event_names(&outcome), ["status", "overview"]);
        assert_eq!(outcome.events[0]["status"], "working");
        assert_eq!(outcome.events[0]["unread"], false);
        // Completion while not viewed -> idle + unread.
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=idle:app=pi\x07",
            2000,
        );
        assert_eq!(outcome.events[0]["status"], "idle");
        assert_eq!(outcome.events[0]["unread"], true);
        assert_eq!(
            outcome.events[1]["overview"]["sessions"][&id]["unreadSince"],
            2000
        );
        // markViewed clears unread and announces it.
        let outcome = reg.handle_command(&json!({
            "cmd": "markViewed", "host": "local", "session": id,
        }));
        assert_eq!(event_names(&outcome), ["status", "overview"]);
        assert_eq!(outcome.events[0]["unread"], false);
        // Completion while viewed raises no unread.
        reg.push_output_at(&id, b"\x1b]7501;state=working:app=pi\x07", 3000);
        let outcome =
            reg.push_output_at(&id, b"\x1b]7501;state=done:app=pi\x07", 4000);
        assert_eq!(outcome.events[0]["status"], "idle");
        assert_eq!(outcome.events[0]["unread"], false);
    }

    #[test]
    fn osc_pi_subagents_child_lifts_idle_root_to_working() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        reg.push_output_at(&id, b"\x1b]7501;state=idle:app=pi\x07", 100);
        // Child record split across chunks, BEL terminated.
        let outcome = reg.push_output_at(
            &id,
            b"text\x1b]7501;state=working:app=pi-sub",
            200,
        );
        assert!(outcome.events.is_empty());
        let outcome = reg.push_output_at(
            &id,
            b"agents:id=subagents/abc123\x07",
            300,
        );
        assert_eq!(outcome.events[0]["status"], "working");
        assert_eq!(
            outcome.events[1]["overview"]["sessions"][&id]
                ["backgroundTasks"],
            1
        );
        assert_eq!(reg.session(&id).unwrap().status(), Status::Working);
        // Child finishes: back to idle, completion is unread.
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=done:app=pi-subagents:id=subagents/abc123\x1b\\",
            400,
        );
        assert_eq!(outcome.events[0]["status"], "idle");
        assert_eq!(outcome.events[0]["unread"], true);
        // A pi-subagents *root* record must not steal status.
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=working:app=pi-subagents\x07",
            500,
        );
        assert!(outcome.events.is_empty());
        assert_eq!(reg.session(&id).unwrap().status(), Status::Idle);
    }

    #[test]
    fn osc_blocked_needs_you_foreign_and_clear() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        // Foreign root app is ignored for a pi session.
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=working:app=codex\x07",
            100,
        );
        assert!(outcome.events.is_empty());
        let outcome = reg.push_output_at(
            &id,
            b"\x1b]7501;state=blocked:kind=permission:app=pi\x07",
            200,
        );
        assert_eq!(outcome.events[0]["status"], "needsYou");
        assert_eq!(outcome.events[0]["reason"], "approval");
        assert_eq!(outcome.events[0]["unread"], true);
        // Root clear drops root + children.
        reg.push_output_at(
            &id,
            b"\x1b]7501;state=working:app=pi-subagents:id=subagents/x\x07",
            300,
        );
        let outcome =
            reg.push_output_at(&id, b"\x1b]7501;state=clear:app=pi\x07", 400);
        assert_eq!(outcome.events[0]["status"], "idle");
        assert_eq!(reg.session(&id).unwrap().background_tasks(), 0);
        // Probe and invalid state are no-ops.
        assert!(reg
            .push_output_at(&id, b"\x1b]7501;?\x1b\\", 500)
            .events
            .is_empty());
        assert!(reg
            .push_output_at(&id, b"\x1b]7501;state=bogus:app=pi\x07", 600)
            .events
            .is_empty());
    }

    #[test]
    fn rename_archive_unarchive_delete_archived() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        // Header shape: renameChat{host,tab,name}.
        let outcome = reg.handle_command(&json!({
            "cmd": "renameChat", "host": "local",
            "tab": id, "name": "  my pi  ",
        }));
        assert_eq!(event_names(&outcome), ["result", "overview"]);
        assert_eq!(
            outcome.events[1]["overview"]["sessions"][&id]["title"],
            "my pi"
        );
        assert_eq!(
            outcome.events[1]["overview"]["tabs"][0]["name"],
            "my pi"
        );
        let outcome = reg.handle_command(&json!({
            "cmd": "renameSession", "host": "local",
            "session": id, "name": "   ",
        }));
        assert_eq!(outcome.events[0]["event"], "error");
        // deleteChat archives a chat (kill + archived row).
        let outcome = reg.handle_command(&json!({
            "cmd": "deleteChat", "host": "local",
            "session": id, "kind": "chat",
        }));
        assert_eq!(outcome.effects, [Effect::Kill { session: id.clone() }]);
        let overview = &outcome.events[1]["overview"];
        assert!(overview["sessions"].get(&id).is_none());
        assert_eq!(overview["tabs"], json!([]));
        assert_eq!(overview["archived"][0]["session"], id);
        assert_eq!(overview["archived"][0]["title"], "my pi");
        assert_eq!(overview["archived"][0]["runtime"], "pi");
        // Resume while archived errors; unarchive restores a
        // stopped, resumable row.
        let outcome = reg.handle_command(&json!({
            "cmd": "resumeSession", "host": "local", "session": id,
        }));
        assert_eq!(outcome.events[0]["event"], "error");
        let outcome = reg.handle_command(&json!({
            "cmd": "unarchiveSession", "host": "local", "session": id,
        }));
        let row = &outcome.events[1]["overview"]["sessions"][&id];
        assert_eq!(row["status"], "stopped");
        assert_eq!(row["resumable"], true);
        // Archive again, then delete the archived row for good.
        reg.archive_session(&id);
        let outcome = reg.handle_command(&json!({
            "cmd": "deleteArchivedSession", "host": "local",
            "session": id,
        }));
        assert_eq!(outcome.events[0]["tag"], "deleteArchived");
        assert!(reg.session(&id).is_none());
        assert_eq!(
            outcome.events[1]["overview"]["archived"],
            json!([])
        );
    }

    #[test]
    fn shell_delete_chat_removes_row() {
        let mut reg = Registry::default();
        let outcome = reg.handle_command(&json!({
            "cmd": "createShell", "host": "local", "program": "cmd",
        }));
        let id = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        let outcome = reg.handle_command(&json!({
            "cmd": "deleteChat", "host": "local",
            "session": id, "kind": "shell",
        }));
        assert_eq!(event_names(&outcome), ["closed", "result", "overview"]);
        assert!(reg.session(&id).is_none());
        assert_eq!(outcome.events[2]["overview"]["archived"], json!([]));
    }

    #[test]
    fn stop_resume_restart_lifecycle() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        reg.push_output(&id, b"old output");
        // Resume while running is an error.
        let outcome = reg.resume_session(&id, 80, 24);
        assert_eq!(outcome.events[0]["event"], "error");
        assert_eq!(outcome.events[0]["tag"], "resume");
        // Stop: kill + closed + stopped overview.
        let outcome = reg.handle_command(&json!({
            "cmd": "stopSession", "host": "local", "session": id,
        }));
        assert_eq!(outcome.effects, [Effect::Kill { session: id.clone() }]);
        assert_eq!(event_names(&outcome), ["closed", "result", "overview"]);
        assert_eq!(
            outcome.events[2]["overview"]["sessions"][&id]["status"],
            "stopped"
        );
        // Resume: same preset respawns, ring cleared.
        let outcome = reg.handle_command(&json!({
            "cmd": "resumeSession", "host": "local",
            "session": id, "cols": 80, "rows": 24,
        }));
        assert_eq!(outcome.events[0]["tag"], "resume");
        assert!(matches!(outcome.effects[..], [Effect::Spawn { .. }]));
        let snapshot = reg.snapshot_event(&id).unwrap();
        assert_eq!(snapshot["data"], "");
        // Restart while running kills first, then spawns.
        let outcome = reg.restart_session(&id, 80, 24);
        assert!(matches!(
            outcome.effects[..],
            [Effect::Kill { .. }, Effect::Spawn { .. }]
        ));
        assert_eq!(outcome.events[0]["tag"], "restart");
    }

    #[test]
    fn resize_input_fork_and_unknown_commands() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        let outcome = reg.handle_command(&json!({
            "cmd": "resize", "host": "local", "session": id,
            "cols": 9999, "rows": 1,
        }));
        assert_eq!(
            outcome.effects,
            [Effect::Resize { session: id.clone(), cols: 512, rows: 8 }]
        );
        assert_eq!(outcome.events[0]["event"], "resized");
        assert_eq!(outcome.events[0]["controller"], json!({"kind": "you"}));
        let outcome = reg.handle_command(&json!({
            "cmd": "input", "host": "local", "session": id,
            "data": B64.encode(b"ls\r"),
        }));
        assert_eq!(
            outcome.effects,
            [Effect::WriteInput { session: id.clone(), data: b"ls\r".to_vec() }]
        );
        let outcome = reg.handle_command(&json!({
            "cmd": "forkSession", "host": "local", "session": id,
        }));
        assert_eq!(outcome.events[0]["event"], "error");
        assert_eq!(outcome.events[0]["tag"], "fork");
        let outcome = reg.handle_command(&json!({
            "cmd": "bogus", "host": "local",
        }));
        assert_eq!(outcome.events[0]["code"], "unknownCommand");
        // Commands for another host are refused, not routed.
        let outcome = reg.handle_command(&json!({
            "cmd": "createChat", "host": "other-host",
        }));
        assert_eq!(outcome.events[0]["code"], "unknownHost");
        assert_eq!(reg.sessions().count(), 1);
    }

    #[test]
    fn exit_and_spawn_failure() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        reg.push_output_at(&id, b"\x1b]7501;state=working:app=pi\x07", 100);
        // Exit mid-turn: closed + stopped + unread.
        let outcome = reg.on_exit_at(&id, Some(1), 200);
        assert_eq!(event_names(&outcome), ["closed", "overview"]);
        let row = &outcome.events[1]["overview"]["sessions"][&id];
        assert_eq!(row["status"], "stopped");
        assert_eq!(row["unread"], true);
        assert_eq!(row["unreadSince"], 200);
        assert_eq!(reg.session(&id).unwrap().exit_code(), Some(1));
        // Spawn failure errors with the pending-create tag.
        let (id2, _) = create_pi(&mut reg);
        let outcome = reg.spawn_failed(&id2, "找不到 pi");
        assert_eq!(outcome.events[0]["event"], "error");
        assert_eq!(outcome.events[0]["tag"], "startChat");
        assert_eq!(
            reg.session(&id2).unwrap().lifecycle(),
            Lifecycle::Stopped
        );
    }

    #[test]
    fn stopped_session_create_then_start_via_resume() {
        let mut reg = Registry::default().with_ring_cap(64);
        let preset = Preset::custom_terminal("init", "cmd", "/k init.bat");
        let id = reg
            .create_session_with_id("fixed-1".into(), &preset, None, 80, 24)
            .unwrap();
        assert_eq!(
            reg.session(&id).unwrap().lifecycle(),
            Lifecycle::Stopped
        );
        assert!(reg
            .create_session_with_id("fixed-1".into(), &preset, None, 80, 24)
            .is_err());
        let outcome = reg.resume_session(&id, 80, 24);
        match &outcome.effects[..] {
            [Effect::Spawn { launch, .. }] => {
                assert_eq!(launch.windows_command_line(), "cmd /k init.bat");
            }
            other => panic!("unexpected effects: {other:?}"),
        }
    }

    #[test]
    fn persisted_round_trip_restores_stopped_resumable() {
        let mut reg = Registry::default();
        // Boss's custom terminal, structured fields included.
        let outcome = reg.handle_command(&json!({
            "cmd": "createShell", "host": "local",
            "program": "cmd", "args": "/k init.bat",
            "label": "init", "cwd": "D:\\Code",
            "env": {"FOO": "bar"}, "cols": 120, "rows": 40,
        }));
        let shell_id = outcome.events[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        let (chat_id, _) = create_pi(&mut reg);
        // Chat finishes unseen (unread), then is archived;
        // the shell keeps running at snapshot time.
        reg.push_output_at(&chat_id, b"\x1b]7501;state=working:app=pi\x07", 100);
        reg.push_output_at(&chat_id, b"\x1b]7501;state=idle:app=pi\x07", 200);
        reg.archive_session(&chat_id);
        assert!(reg.session(&chat_id).unwrap().unread());

        // Round-trip through JSON exactly as the file does.
        let snapshot = reg.persisted_sessions();
        let text = serde_json::to_string(&snapshot).unwrap();
        let records: Vec<PersistedSession> =
            serde_json::from_str(&text).unwrap();
        assert_eq!(records, snapshot);

        let mut restored = Registry::default();
        assert_eq!(restored.restore_persisted(records), 2);
        // Order preserved; both stopped (even the one that
        // was running), empty ring, resumable in overview.
        let ids: Vec<&str> =
            restored.sessions().map(|s| s.id()).collect();
        assert_eq!(ids, [shell_id.as_str(), chat_id.as_str()]);
        let shell = restored.session(&shell_id).unwrap();
        assert_eq!(shell.lifecycle(), Lifecycle::Stopped);
        assert_eq!(shell.title(), "init");
        assert_eq!(shell.kind(), SessionKind::Shell);
        assert_eq!(shell.runtime(), "shell");
        assert_eq!((shell.cols(), shell.rows()), (120, 40));
        assert_eq!(shell.launch().program, "cmd");
        assert_eq!(shell.launch().args_tail, "/k init.bat");
        assert_eq!(shell.launch().cwd.as_deref(), Some("D:\\Code"));
        assert_eq!(shell.launch().env["FOO"], "bar");
        assert_eq!(
            restored.snapshot_event(&shell_id).unwrap()["data"],
            ""
        );
        let overview = restored.overview();
        assert_eq!(overview["sessions"][&shell_id]["status"], "stopped");
        assert_eq!(overview["sessions"][&shell_id]["resumable"], true);
        // Archived + unread survive.
        let chat = restored.session(&chat_id).unwrap();
        assert!(chat.is_archived());
        assert!(chat.unread());
        assert_eq!(chat.unread_since(), 200);
        assert_eq!(overview["archived"][0]["session"], chat_id);
        // Resume re-runs the stored launch spec verbatim.
        let outcome = restored.resume_session(&shell_id, 120, 40);
        match &outcome.effects[..] {
            [Effect::Spawn { launch, cols, rows, .. }] => {
                assert_eq!(
                    launch.windows_command_line(),
                    "cmd /k init.bat"
                );
                assert_eq!((*cols, *rows), (120, 40));
            }
            other => panic!("unexpected effects: {other:?}"),
        }
        // New creates do not collide with restored own-<n>.
        let (new_id, _) = create_pi(&mut restored);
        assert_ne!(new_id, shell_id);
        assert_ne!(new_id, chat_id);
    }

    #[test]
    fn restore_skips_invalid_and_duplicate_records() {
        let mut reg = Registry::default();
        let (id, _) = create_pi(&mut reg);
        let good = reg.persisted_sessions().remove(0);
        let mut empty_program = good.clone();
        empty_program.id = "own-99".into();
        empty_program.launch.program = "  ".into();
        let mut empty_id = good.clone();
        empty_id.id = String::new();
        let mut fresh = Registry::default();
        // Duplicate id, empty program and empty id are
        // skipped; the one good record still restores.
        assert_eq!(
            fresh.restore_persisted([
                good.clone(),
                good,
                empty_program,
                empty_id,
            ]),
            1
        );
        assert_eq!(fresh.session(&id).unwrap().lifecycle(), Lifecycle::Stopped);
        // Missing optional fields degrade to defaults.
        let record: PersistedSession = serde_json::from_value(json!({
            "id": "own-7", "title": "", "kind": "shell",
            "runtime": "shell", "preset_name": "cmd",
            "launch": {"program": "cmd"},
        }))
        .unwrap();
        assert_eq!(fresh.restore_persisted([record]), 1);
        let session = fresh.session("own-7").unwrap();
        assert_eq!(session.title(), "cmd");
        assert_eq!((session.cols(), session.rows()), (80, 24));
        assert!(!session.is_archived() && !session.unread());
    }
}
