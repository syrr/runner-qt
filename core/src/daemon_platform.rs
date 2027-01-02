//! Platform layer for runner-qt's own daemon (P0, see
//! `docs/protocol/04-p0-plan.md` §3.3/§3.4/§5 step 1).
//!
//! `daemon.rs` is the platform-independent session registry;
//! this module is everything that touches the OS underneath
//! it:
//!
//! * [`PtyChild`] -- ConPTY spawn / resize / kill-tree for
//!   one preset process (pi, cmd, `cmd /k init.bat`, ...).
//!   The child is created suspended, assigned to a job
//!   object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then
//!   resumed, so `stop`/`delete`/daemon-exit cannot leave a
//!   process tree behind (breakaway children excepted, plan
//!   §7.7).
//! * [`PipeServer`] / [`connect_pipe`] / [`PipeStream`] --
//!   the daemon named pipe. Byte-mode, overlapped (reader
//!   and writer threads on cloned handles, same lesson as
//!   `local.rs::win_pipe`), `PIPE_REJECT_REMOTE_CLIENTS`,
//!   first-instance flag on the first accept, and a
//!   protected DACL granting only the pipe owner (the user
//!   who started the daemon) -- the pipe accepts arbitrary
//!   `program`/`args`, i.e. arbitrary code execution, so it
//!   must never fall back to the default pipe DACL (plan
//!   §7.4). If the SDDL cannot be converted, bind fails
//!   closed.
//! * Pure helpers (all platforms, unit-tested):
//!   [`resolve_program`] (PATH+PATHEXT), [`env_block`],
//!   [`clamp_size`], [`pipe_name_for_home`] /
//!   [`default_pipe_name`], and the frame codec
//!   ([`Frame`], same wire as `local.rs::Frame`: u32 LE
//!   length including the kind byte, then kind, then
//!   payload).
//!
//! Wiring note: this file is not yet declared in `lib.rs`
//! (`pub mod daemon_platform;` plus the `windows-sys`
//! features below is the next step); it depends only on
//! `crate::daemon::LaunchSpec` and, on Windows,
//! `windows-sys` 0.52 with features `Win32_Foundation`,
//! `Win32_System_Console` (both already enabled) plus
//! `Win32_Security`, `Win32_Security_Authorization`,
//! `Win32_Storage_FileSystem`, `Win32_System_IO`,
//! `Win32_System_Pipes`, `Win32_System_Threading` and
//! `Win32_System_JobObjects`. Non-Windows builds get stubs
//! returning `io::ErrorKind::Unsupported` so `cargo test`
//! on the dev machine keeps working (plan §3.2); the pure
//! helpers are real everywhere.
//!
//! Threading model the daemon is expected to use per
//! session: one reader thread draining [`PtyChild::take_reader`]
//! into `Registry::push_output`, one waiter thread in
//! [`PtyChild::wait`] reporting `Registry::on_exit`, input
//! written through a per-session queue into
//! [`PtyChild::write_input`] (synchronous; blocks while the
//! child is not reading). `wait`/`kill` close the
//! pseudoconsole, which is what finally EOFs the reader --
//! a naturally exited child alone does not, because conhost
//! holds the output pipe open until `ClosePseudoConsole`.

use crate::daemon::LaunchSpec;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::atomic::AtomicBool;

// ----------------------------------------------------------------
// Frame codec (plan §3.3; wire-identical to local.rs::Frame)
// ----------------------------------------------------------------

/// HELLO / WELCOME / CMD / EVENT / INPUT kinds. Numbers
/// reuse the official wire slots for the same roles
/// (HELLO=1, WELCOME=2, REQUEST=5, EVENT=7, INPUT=13 in
/// `local.rs`) so the two codecs can merge later; this is
/// still our own protocol, not the official runnerd wire.
pub const FRAME_HELLO: u8 = 1;
pub const FRAME_WELCOME: u8 = 2;
pub const FRAME_CMD: u8 = 5;
pub const FRAME_EVENT: u8 = 7;
pub const FRAME_INPUT: u8 = 13;

/// Same cap as `local.rs::MAX_FRAME`.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn json(kind: u8, value: &serde_json::Value) -> Frame {
        Frame {
            kind,
            payload: serde_json::to_vec(value).unwrap_or_default(),
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let len = self.payload.len() + 1;
        if len > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame too large",
            ));
        }
        let mut bytes = Vec::with_capacity(len + 4);
        bytes.extend_from_slice(&(len as u32).to_le_bytes());
        bytes.push(self.kind);
        bytes.extend_from_slice(&self.payload);
        Ok(bytes)
    }

    pub fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(&self.encode()?)
    }

    pub fn read(reader: &mut impl Read) -> io::Result<Frame> {
        let mut header = [0u8; 4];
        reader.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header) as usize;
        if !(1..=MAX_FRAME).contains(&len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid frame length",
            ));
        }
        let mut bytes = vec![0u8; len];
        reader.read_exact(&mut bytes)?;
        Ok(Frame {
            kind: bytes[0],
            payload: bytes[1..].to_vec(),
        })
    }

    pub fn decode_json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.payload).ok()
    }
}

/// INPUT payload: u16 LE session-id length + session id +
/// raw bytes (same layout as `local.rs::session_payload`
/// followed by the input data).
pub fn input_payload(session: &str, data: &[u8]) -> io::Result<Vec<u8>> {
    let len = u16::try_from(session.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "session id too long"))?;
    let mut payload = Vec::with_capacity(2 + session.len() + data.len());
    payload.extend_from_slice(&len.to_le_bytes());
    payload.extend_from_slice(session.as_bytes());
    payload.extend_from_slice(data);
    Ok(payload)
}

pub fn parse_input_payload(payload: &[u8]) -> io::Result<(String, Vec<u8>)> {
    if payload.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short input frame",
        ));
    }
    let len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short input frame",
        ));
    }
    let session = String::from_utf8_lossy(&payload[2..2 + len]).into_owned();
    Ok((session, payload[2 + len..].to_vec()))
}

// ----------------------------------------------------------------
// Pure launch helpers (plan §3.4)
// ----------------------------------------------------------------

/// Same clamps as the registry / official path
/// (cols 20..=512, rows 8..=256), narrowed for `COORD`.
pub fn clamp_size(cols: u64, rows: u64) -> (u16, u16) {
    (cols.clamp(20, 512) as u16, rows.clamp(8, 256) as u16)
}

pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

fn has_path_separator(program: &str) -> bool {
    program.contains('\\') || program.contains('/')
}

fn has_extension(program: &str) -> bool {
    let base = program.rsplit(['\\', '/']).next().unwrap_or(program);
    base.rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
}

fn pathext_list(pathext: Option<&str>) -> Vec<String> {
    let raw = pathext
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            // PATHEXT is conventionally upper-case; the
            // resolved path reads better (and compares
            // equal in tests) with a lower-case suffix.
            let s = s.to_ascii_lowercase();
            if s.starts_with('.') {
                s
            } else {
                format!(".{s}")
            }
        })
        .collect();
    // .ps1 is absent from the default PATHEXT, yet pi's
    // Windows shim may be pi.ps1 (beside an extensionless
    // shell shim). Append it last so PATHEXT order still
    // wins (.cmd before .ps1 by default) while a ps1-only
    // install still resolves and gets the powershell wrap.
    if !exts.iter().any(|e| e == ".ps1") {
        exts.push(".ps1".to_string());
    }
    exts
}

/// Resolve a preset `program` to the file CreateProcess
/// should run, plan §3.4 step 1. Pure: `exists` decides
/// what is a file, so PATH/PATHEXT order is unit-testable
/// off Windows.
///
/// Rules: a program containing a path separator is tried
/// as-is when it has an extension; extensionless, each
/// PATHEXT suffix (plus `.ps1` last) is tried before the
/// exact file. A bare name is searched per PATH directory
/// in order (quoted entries unquoted, empty entries
/// skipped -- the current directory is deliberately *not*
/// searched). An extensionless exact file never beats a
/// `name + ext` candidate: npm-style shim dirs hold `pi`
/// (a shell script CreateProcess rejects, os error 193)
/// beside `pi.cmd` / `pi.ps1`, and真机 2027-01-02 the
/// exact `...\bin\pi` won and pi failed to start. The
/// exact extensionless file is only a last-resort fallback
/// after every directory. Returns `None` when nothing
/// matches; the caller reports not-found instead of
/// letting CreateProcess guess.
pub fn resolve_program(
    program: &str,
    path_var: Option<&str>,
    pathext_var: Option<&str>,
    exists: impl Fn(&str) -> bool,
) -> Option<String> {
    let program = program.trim().trim_matches('"');
    if program.is_empty() {
        return None;
    }
    let exts = pathext_list(pathext_var);
    // Extension-bearing name: exact file only.
    // Extensionless: `base + ext` candidates only here;
    // the exact file is handled by the caller as fallback
    // so it cannot shadow a runnable .cmd/.ps1 shim.
    let try_candidate = |base: &str| -> Option<String> {
        if has_extension(base) {
            return exists(base).then(|| base.to_string());
        }
        for ext in &exts {
            let candidate = format!("{base}{ext}");
            if exists(&candidate) {
                return Some(candidate);
            }
        }
        None
    };
    if has_path_separator(program) {
        return try_candidate(program).or_else(|| exists(program).then(|| program.to_string()));
    }
    let mut exact_fallback: Option<String> = None;
    for dir in path_var.unwrap_or_default().split(';') {
        let dir = dir.trim().trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        let base = if dir.ends_with('\\') || dir.ends_with('/') {
            format!("{dir}{program}")
        } else {
            format!("{dir}\\{program}")
        };
        if let Some(found) = try_candidate(&base) {
            return Some(found);
        }
        if exact_fallback.is_none() && exists(&base) {
            exact_fallback = Some(base);
        }
    }
    exact_fallback
}

/// Whether `launch.program` resolves to a real file the
/// same way spawn resolves it (preset env overlay wins
/// over the daemon environment for PATH/PATHEXT). Backs
/// the companion catalog's `available` flag; resolution
/// only, nothing is executed. Windows uses the exact
/// PATH+PATHEXT rules of [`resolve_program`]; other
/// platforms (dev/test only -- the daemon ships on
/// Windows) fall back to a POSIX PATH search.
pub fn program_available(launch: &LaunchSpec) -> bool {
    let env_get = |key: &str| -> Option<String> {
        launch
            .env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var(key).ok())
    };
    if cfg!(windows) {
        return resolve_program(
            &launch.program,
            env_get("PATH").as_deref(),
            env_get("PATHEXT").as_deref(),
            |candidate| std::path::Path::new(candidate).is_file(),
        )
        .is_some();
    }
    let program = launch.program.trim().trim_matches('"');
    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    env_get("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| std::path::Path::new(dir).join(program).is_file())
}

/// `launch` with `program` replaced by its resolved path,
/// so `LaunchSpec::windows_command_line` sees the real
/// extension and applies the `cmd.exe /d /c` batch wrapper
/// for `.bat`/`.cmd` shims and the `powershell.exe -File`
/// wrapper for `.ps1` shims (plan §3.4 step 2).
pub fn resolved_launch(launch: &LaunchSpec, resolved_program: &str) -> LaunchSpec {
    let mut launch = launch.clone();
    launch.program = resolved_program.to_string();
    launch
}

/// Windows Unicode environment block (`CREATE_UNICODE_ENVIRONMENT`):
/// `base` overlaid with `overlay` (case-insensitive keys,
/// overlay wins, an empty overlay value deletes the
/// variable), sorted by upper-cased key, `KEY=value\0`
/// entries and a final `\0`. Pure and unit-tested; the
/// spawn path passes `std::env::vars_os` as `base` only
/// when the overlay is non-empty (empty overlay inherits
/// the daemon environment verbatim).
pub fn env_block(
    base: impl IntoIterator<Item = (String, String)>,
    overlay: &BTreeMap<String, String>,
) -> Vec<u16> {
    let mut vars: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (key, value) in base {
        vars.insert(key.to_ascii_uppercase(), (key, value));
    }
    for (key, value) in overlay {
        let upper = key.to_ascii_uppercase();
        if value.is_empty() {
            vars.remove(&upper);
        } else {
            vars.insert(upper, (key.clone(), value.clone()));
        }
    }
    let mut block = Vec::new();
    for (_, (key, value)) in vars {
        block.extend(format!("{key}={value}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

// ----------------------------------------------------------------
// Pipe name (plan §3.3)
// ----------------------------------------------------------------

/// `\\.\pipe\syrr.RunnerQt.daemon.<12 hex>` where the hex
/// is the first 12 chars of SHA-256 over the home path,
/// copying `app/single_instance.h::defaultName()` (which
/// hashes Qt's `QDir::homePath()`: forward slashes, no
/// trailing slash -- normalized here so a `USERPROFILE`
/// with backslashes hashes the same).
pub fn pipe_name_for_home(home: &str) -> String {
    let normalized = home.replace('\\', "/");
    let normalized = normalized.trim_end_matches('/');
    let digest = sha256(normalized.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!(r"\\.\pipe\syrr.RunnerQt.daemon.{hex}")
}

/// Per-user pipe name from `USERPROFILE` (Windows) or
/// `HOME`. Falls back to a fixed suffix when neither is
/// set; the DACL still scopes it to the creating user.
pub fn default_pipe_name() -> String {
    let home = std::env::var("USERPROFILE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    pipe_name_for_home(&home)
}

/// Minimal SHA-256 (FIPS 180-4) so the pipe name matches
/// the Qt single-instance hash without a new crate.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 32];
    for (i, value) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&value.to_be_bytes());
    }
    out
}

#[cfg_attr(windows, allow(dead_code))]
fn unsupported<T>(what: &str) -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("自有 daemon 平台层仅支持 Windows：{what}"),
    ))
}

// ----------------------------------------------------------------
// Platform implementation
// ----------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE,
        ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Console::{
        ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, CreatePipe, DisconnectNamedPipe,
        GetNamedPipeClientProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
        GetExitCodeProcess, InitializeProcThreadAttributeList, ResumeThread, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE, PROCESS_INFORMATION,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    const DUPLICATE_SAME_ACCESS: u32 = 2;
    /// GUI + `--daemon-stop` + a probe or two; not a public
    /// server, so a small instance cap is a feature.
    const PIPE_MAX_INSTANCES: u32 = 8;
    const PIPE_BUFFER: u32 = 64 * 1024;
    /// Protected DACL, owner full control, nobody else.
    /// The owner is the user who created the pipe (the
    /// daemon); same-user GUI clients connect as owner.
    const PIPE_SDDL: &str = "D:P(A;;GA;;;OW)";

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    fn last_error() -> io::Error {
        io::Error::last_os_error()
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(last_error())
        } else {
            Ok(())
        }
    }

    /// Owned kernel handle; closes on drop. Handles are
    /// process-wide and the operations used here (wait,
    /// terminate, overlapped I/O with per-op events) are
    /// safe to issue concurrently on one handle.
    struct OwnedHandle(HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn new(handle: HANDLE) -> io::Result<Self> {
            if handle == 0 || handle == INVALID_HANDLE_VALUE {
                Err(last_error())
            } else {
                Ok(Self(handle))
            }
        }
        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    // ---- ConPTY child ----

    struct PtyInner {
        pid: u32,
        process: OwnedHandle,
        job: OwnedHandle,
        hpcon: Mutex<Option<HPCON>>,
        input: Mutex<Option<OwnedHandle>>,
        reader: Mutex<Option<OwnedHandle>>,
    }

    impl PtyInner {
        fn close_pseudoconsole(&self) {
            if let Some(hpcon) = self.hpcon.lock().unwrap().take() {
                unsafe { ClosePseudoConsole(hpcon) };
            }
        }
        fn close_input(&self) {
            // Dropping the handle EOFs the child's stdin.
            let _ = self.input.lock().unwrap().take();
        }
    }

    /// One preset process under ConPTY, in its own job
    /// object. Cheap to clone the `Arc` semantics via
    /// `&self` methods from reader/waiter/input threads.
    /// Dropping terminates the whole tree (kill-on-close
    /// would do it anyway; explicit is sooner).
    pub struct PtyChild {
        inner: Arc<PtyInner>,
    }

    /// Blocking reader over the ConPTY output pipe.
    /// `Ok(0)` on EOF (child exited and the pseudoconsole
    /// was closed by `wait`/`kill`, or conhost went away).
    pub struct PtyReader {
        handle: OwnedHandle,
    }

    impl Read for PtyReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            let mut read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    self.handle.raw(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut read,
                    ptr::null_mut(),
                )
            };
            if ok != 0 {
                return Ok(read as usize);
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                Ok(0)
            } else {
                Err(io::Error::from_raw_os_error(err as i32))
            }
        }
    }

    impl PtyChild {
        /// Resolve, wrap (`.bat`/`.cmd` via `cmd.exe /d /c`,
        /// inside `windows_command_line`) and spawn
        /// `launch` under a fresh pseudoconsole of the
        /// clamped size. `cwd` defaults to the user home;
        /// a nonexistent cwd or unresolvable program is an
        /// error before anything is created (plan §3.4).
        pub fn spawn(launch: &LaunchSpec, cols: u64, rows: u64) -> io::Result<Self> {
            launch
                .validate()
                .map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
            let env_get = |key: &str| -> Option<String> {
                launch
                    .env
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.is_empty())
                    .or_else(|| std::env::var(key).ok())
            };
            let resolved = resolve_program(
                &launch.program,
                env_get("PATH").as_deref(),
                env_get("PATHEXT").as_deref(),
                |candidate| Path::new(candidate).is_file(),
            )
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("找不到启动程序：{}", launch.program),
                )
            })?;
            let launch = resolved_launch(launch, &resolved);
            let cwd = match &launch.cwd {
                Some(cwd) if !cwd.trim().is_empty() => cwd.clone(),
                _ => std::env::var("USERPROFILE")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ".".to_string()),
            };
            if !Path::new(&cwd).is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("工作目录不存在：{cwd}"),
                ));
            }
            let (cols, rows) = clamp_size(cols, rows);
            let size = COORD {
                X: cols as i16,
                Y: rows as i16,
            };

            // Anonymous pipes feeding the pseudoconsole.
            // Our ends: write input, read output. The other
            // ends are handed to CreatePseudoConsole and
            // closed here right after.
            let (pty_in, our_in) = create_pipe()?;
            let (our_out, pty_out) = create_pipe()?;
            let mut hpcon: HPCON = 0;
            let hr =
                unsafe { CreatePseudoConsole(size, pty_in.raw(), pty_out.raw(), 0, &mut hpcon) };
            drop(pty_in);
            drop(pty_out);
            if hr < 0 {
                return Err(io::Error::from_raw_os_error(hr));
            }
            // From here on, failures must close the
            // pseudoconsole; guard it until ownership moves
            // into PtyInner.
            let hpcon_guard = HpconGuard(Some(hpcon));

            let job = create_job()?;

            // Attribute list carrying the pseudoconsole.
            let mut attr_size: usize = 0;
            unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size) };
            if attr_size == 0 {
                return Err(last_error());
            }
            let mut attr_buf = vec![0usize; attr_size.div_ceil(8)];
            let attr_list = attr_buf.as_mut_ptr() as *mut core::ffi::c_void;
            check(unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) })?;
            let attr_guard = AttrListGuard(attr_list);
            check(unsafe {
                UpdateProcThreadAttribute(
                    attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    hpcon as *const core::ffi::c_void,
                    std::mem::size_of::<HPCON>(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            })?;

            let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            // STARTF_USESTDHANDLES with NULL hStd* (zeroed
            // above): without it, when the daemon's own
            // stdio is redirected to a non-console handle
            // (log file, service, test script), Windows
            // clones the parent's std handles into the
            // console child despite bInheritHandles=0, and
            // child text output bypasses the pseudoconsole
            // into the daemon's stdout -- PTY stream sees
            // only VT redraws/title, OSC records never
            // arrive. NULL handles make console init bind
            // the pseudoconsole as stdio (Windows Terminal
            // / node-pty do the same). P0真机 2027-01-02.
            startup.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            startup.lpAttributeList = attr_list;

            let mut command_line = wide(&launch.windows_command_line());
            let cwd_wide = wide(&cwd);
            // Empty overlay: inherit the daemon environment
            // verbatim (null block). Otherwise overlay it.
            let env_block = if launch.env.is_empty() {
                None
            } else {
                Some(env_block(
                    std::env::vars_os()
                        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
                    &launch.env,
                ))
            };
            let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            // Name the resolved program on failure: the raw
            // OS error alone ("%1 is not a valid Win32
            // application", os error 193 for a bare .ps1)
            // does not say which file was attempted.
            let spawn_result = check(unsafe {
                CreateProcessW(
                    ptr::null(),
                    command_line.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                    env_block
                        .as_ref()
                        .map(|b| b.as_ptr() as *const core::ffi::c_void)
                        .unwrap_or(ptr::null()),
                    cwd_wide.as_ptr(),
                    &startup.StartupInfo,
                    &mut process_info,
                )
            });
            spawn_result.map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("启动 {} 失败：{err}", launch.program),
                )
            })?;
            drop(attr_guard);
            let process = OwnedHandle::new(process_info.hProcess)?;
            let thread = OwnedHandle::new(process_info.hThread)?;
            // Assign before resuming: a running child could
            // fork outside the job. Fail closed -- never
            // leave an unjobbed preset process behind.
            if unsafe { AssignProcessToJobObject(job.raw(), process.raw()) } == 0 {
                let err = last_error();
                unsafe { TerminateProcess(process.raw(), 1) };
                return Err(err);
            }
            if unsafe { ResumeThread(thread.raw()) } == u32::MAX {
                let err = last_error();
                unsafe { TerminateJobObject(job.raw(), 1) };
                return Err(err);
            }
            drop(thread);
            let hpcon = hpcon_guard.into_inner();
            Ok(Self {
                inner: Arc::new(PtyInner {
                    pid: process_info.dwProcessId,
                    process,
                    job,
                    hpcon: Mutex::new(Some(hpcon)),
                    input: Mutex::new(Some(our_in)),
                    reader: Mutex::new(Some(our_out)),
                }),
            })
        }

        pub fn pid(&self) -> u32 {
            self.inner.pid
        }

        /// Take the output reader (once). The daemon's
        /// reader thread owns it from here.
        pub fn take_reader(&self) -> Option<PtyReader> {
            self.inner
                .reader
                .lock()
                .unwrap()
                .take()
                .map(|handle| PtyReader { handle })
        }

        /// Write all of `data` to the child's stdin.
        /// Synchronous: blocks while the child is not
        /// reading, so callers serialize through a queue.
        pub fn write_input(&self, data: &[u8]) -> io::Result<()> {
            let guard = self.inner.input.lock().unwrap();
            let Some(input) = guard.as_ref() else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "会话输入已关闭"));
            };
            let mut written_total = 0;
            while written_total < data.len() {
                let mut written: u32 = 0;
                let ok = unsafe {
                    WriteFile(
                        input.raw(),
                        data[written_total..].as_ptr(),
                        (data.len() - written_total) as u32,
                        &mut written,
                        ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(last_error());
                }
                if written == 0 {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "写入会话输入失败"));
                }
                written_total += written as usize;
            }
            Ok(())
        }

        pub fn resize(&self, cols: u64, rows: u64) -> io::Result<()> {
            let (cols, rows) = clamp_size(cols, rows);
            let guard = self.inner.hpcon.lock().unwrap();
            let Some(hpcon) = *guard else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "会话已停止"));
            };
            let hr = unsafe {
                ResizePseudoConsole(
                    hpcon,
                    COORD {
                        X: cols as i16,
                        Y: rows as i16,
                    },
                )
            };
            if hr < 0 {
                Err(io::Error::from_raw_os_error(hr))
            } else {
                Ok(())
            }
        }

        /// Terminate the whole job (process tree), then
        /// close input + pseudoconsole so the reader EOFs.
        /// Idempotent; safe after natural exit.
        pub fn kill(&self) {
            unsafe { TerminateJobObject(self.inner.job.raw(), 1) };
            self.inner.close_input();
            self.inner.close_pseudoconsole();
        }

        /// Block until the child exits; returns its exit
        /// code. Closes input + pseudoconsole afterwards so
        /// the reader thread drains to EOF -- call this
        /// from the waiter thread, not before the reader
        /// has been started.
        pub fn wait(&self) -> io::Result<i32> {
            let waited = unsafe { WaitForSingleObject(self.inner.process.raw(), INFINITE) };
            if waited != WAIT_OBJECT_0 {
                return Err(last_error());
            }
            let code = self.exit_code()?;
            self.inner.close_input();
            self.inner.close_pseudoconsole();
            Ok(code)
        }

        /// `Ok(None)` while still running.
        pub fn try_wait(&self) -> io::Result<Option<i32>> {
            let waited = unsafe { WaitForSingleObject(self.inner.process.raw(), 0) };
            match waited {
                WAIT_OBJECT_0 => Ok(Some(self.exit_code()?)),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(last_error()),
            }
        }

        fn exit_code(&self) -> io::Result<i32> {
            let mut code: u32 = 0;
            check(unsafe { GetExitCodeProcess(self.inner.process.raw(), &mut code) })?;
            Ok(code as i32)
        }
    }

    impl std::fmt::Debug for PtyChild {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PtyChild")
                .field("pid", &self.pid())
                .finish()
        }
    }

    impl std::fmt::Debug for PipeStream {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PipeStream")
                .field("handle", &self.handle.raw())
                .finish()
        }
    }

    impl Drop for PtyChild {
        fn drop(&mut self) {
            self.kill();
        }
    }

    struct HpconGuard(Option<HPCON>);
    impl HpconGuard {
        fn into_inner(mut self) -> HPCON {
            self.0.take().unwrap_or(0)
        }
    }
    impl Drop for HpconGuard {
        fn drop(&mut self) {
            if let Some(hpcon) = self.0.take() {
                unsafe { ClosePseudoConsole(hpcon) };
            }
        }
    }

    struct AttrListGuard(*mut core::ffi::c_void);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }

    fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read: HANDLE = 0;
        let mut write: HANDLE = 0;
        check(unsafe { CreatePipe(&mut read, &mut write, ptr::null(), PIPE_BUFFER) })?;
        Ok((OwnedHandle::new(read)?, OwnedHandle::new(write)?))
    }

    fn create_job() -> io::Result<OwnedHandle> {
        let job = OwnedHandle::new(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })?;
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        Ok(job)
    }

    // ---- Named pipe ----

    /// Overlapped named-pipe stream (either end). Clone
    /// with [`PipeStream::try_clone`] for concurrent
    /// reader/writer threads; each operation carries its
    /// own OVERLAPPED + event.
    pub struct PipeStream {
        handle: OwnedHandle,
    }

    impl PipeStream {
        pub fn try_clone(&self) -> io::Result<Self> {
            let mut target: HANDLE = 0;
            check(unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    self.handle.raw(),
                    GetCurrentProcess(),
                    &mut target,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            })?;
            Ok(Self {
                handle: OwnedHandle::new(target)?,
            })
        }

        /// Server side: pid of the connected client (for
        /// HELLO diagnostics), `None` when unavailable.
        pub fn client_pid(&self) -> Option<u32> {
            let mut pid: u32 = 0;
            let ok = unsafe { GetNamedPipeClientProcessId(self.handle.raw(), &mut pid) };
            (ok != 0).then_some(pid)
        }

        /// Server side: disconnect the client. The stream
        /// should be dropped right after; each accept
        /// creates a fresh instance.
        pub fn disconnect(&self) {
            unsafe { DisconnectNamedPipe(self.handle.raw()) };
        }

        fn overlapped_io(&self, write: bool, buffer: &mut [u8]) -> io::Result<usize> {
            let event = OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event.raw();
            let mut transferred: u32 = 0;
            let started = unsafe {
                if write {
                    WriteFile(
                        self.handle.raw(),
                        buffer.as_ptr(),
                        buffer.len() as u32,
                        &mut transferred,
                        &mut overlapped,
                    )
                } else {
                    ReadFile(
                        self.handle.raw(),
                        buffer.as_mut_ptr(),
                        buffer.len() as u32,
                        &mut transferred,
                        &mut overlapped,
                    )
                }
            };
            if started != 0 {
                return Ok(transferred as usize);
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    return Ok(0);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let done =
                unsafe { GetOverlappedResult(self.handle.raw(), &overlapped, &mut transferred, 1) };
            if done != 0 {
                Ok(transferred as usize)
            } else {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    Ok(0)
                } else {
                    Err(io::Error::from_raw_os_error(err as i32))
                }
            }
        }
    }

    impl Read for PipeStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            self.overlapped_io(false, buffer)
        }
    }

    impl Write for PipeStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            // overlapped_io takes &mut for the read path;
            // the write path never mutates through it.
            let mut copy = buffer.to_vec();
            self.overlapped_io(true, &mut copy)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Daemon-side pipe listener. The first `accept`
    /// creates the pipe with `FILE_FLAG_FIRST_PIPE_INSTANCE`
    /// so a second daemon (or a squatter) fails instead of
    /// silently sharing the name; later accepts create
    /// further instances of the same pipe.
    pub struct PipeServer {
        name: String,
        first: bool,
    }

    impl PipeServer {
        pub fn new(name: impl Into<String>) -> Self {
            Self {
                name: name.into(),
                first: true,
            }
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        /// Block until a client connects or `stop` is set
        /// (polled every 100 ms; `Ok(None)` then). One
        /// instance per call -- loop for the next client.
        pub fn accept(&mut self, stop: &AtomicBool) -> io::Result<Option<PipeStream>> {
            let stream = self.create_instance()?;
            self.first = false;
            let event = OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event.raw();
            let started = unsafe { ConnectNamedPipe(stream.handle.raw(), &mut overlapped) };
            if started != 0 {
                return Ok(Some(stream));
            }
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => Ok(Some(stream)),
                ERROR_IO_PENDING => loop {
                    let waited = unsafe { WaitForSingleObject(event.raw(), 100) };
                    if waited == WAIT_OBJECT_0 {
                        let mut transferred: u32 = 0;
                        check(unsafe {
                            GetOverlappedResult(
                                stream.handle.raw(),
                                &overlapped,
                                &mut transferred,
                                0,
                            )
                        })?;
                        return Ok(Some(stream));
                    }
                    if waited != WAIT_TIMEOUT {
                        return Err(last_error());
                    }
                    if stop.load(Ordering::Relaxed) {
                        unsafe { CancelIoEx(stream.handle.raw(), &overlapped) };
                        let mut transferred: u32 = 0;
                        unsafe {
                            GetOverlappedResult(
                                stream.handle.raw(),
                                &overlapped,
                                &mut transferred,
                                1,
                            )
                        };
                        return Ok(None);
                    }
                },
                err => Err(io::Error::from_raw_os_error(err as i32)),
            }
        }

        fn create_instance(&self) -> io::Result<PipeStream> {
            // Owner-only DACL, fail closed: a pipe with the
            // default DACL would let other local users drive
            // arbitrary preset programs.
            let sddl = wide(PIPE_SDDL);
            let mut descriptor: *mut core::ffi::c_void = ptr::null_mut();
            check(unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut(),
                )
            })?;
            let attrs = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let name = wide(&self.name);
            let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if self.first {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let handle = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    open_mode,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_MAX_INSTANCES,
                    PIPE_BUFFER,
                    PIPE_BUFFER,
                    0,
                    &attrs,
                )
            };
            unsafe { LocalFree(descriptor) };
            Ok(PipeStream {
                handle: OwnedHandle::new(handle)?,
            })
        }
    }

    /// Client side: connect to the daemon pipe, retrying
    /// while it is busy or not created yet (daemon still
    /// starting) until `timeout` elapses. A zero timeout is
    /// a single attempt -- the connect-or-spawn decision
    /// belongs to the caller.
    pub fn connect_pipe(name: &str, timeout: Duration) -> io::Result<PipeStream> {
        let deadline = Instant::now() + timeout;
        let name_wide = wide(name);
        loop {
            let handle = unsafe {
                CreateFileW(
                    name_wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    0,
                )
            };
            if handle != INVALID_HANDLE_VALUE && handle != 0 {
                return Ok(PipeStream {
                    handle: OwnedHandle::new(handle)?,
                });
            }
            let err = unsafe { GetLastError() };
            let retryable = err == ERROR_PIPE_BUSY || err == ERROR_FILE_NOT_FOUND;
            if !retryable || Instant::now() >= deadline {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if err == ERROR_PIPE_BUSY {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(1000) as u32;
                unsafe { WaitNamedPipeW(name_wide.as_ptr(), remaining.max(1)) };
            } else {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use std::time::Duration;

    #[derive(Debug)]
    pub struct PtyChild;
    #[derive(Debug)]
    pub struct PtyReader;
    #[derive(Debug)]
    pub struct PipeStream;
    pub struct PipeServer {
        name: String,
    }

    impl PtyChild {
        pub fn spawn(_launch: &LaunchSpec, _cols: u64, _rows: u64) -> io::Result<Self> {
            unsupported("ConPTY spawn")
        }
        pub fn pid(&self) -> u32 {
            0
        }
        pub fn take_reader(&self) -> Option<PtyReader> {
            None
        }
        pub fn write_input(&self, _data: &[u8]) -> io::Result<()> {
            unsupported("ConPTY input")
        }
        pub fn resize(&self, _cols: u64, _rows: u64) -> io::Result<()> {
            unsupported("ConPTY resize")
        }
        pub fn kill(&self) {}
        pub fn wait(&self) -> io::Result<i32> {
            unsupported("ConPTY wait")
        }
        pub fn try_wait(&self) -> io::Result<Option<i32>> {
            unsupported("ConPTY wait")
        }
    }

    impl Read for PtyReader {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            unsupported("ConPTY output")
        }
    }

    impl PipeStream {
        pub fn try_clone(&self) -> io::Result<Self> {
            unsupported("named pipe clone")
        }
        pub fn client_pid(&self) -> Option<u32> {
            None
        }
        pub fn disconnect(&self) {}
    }

    impl Read for PipeStream {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            unsupported("named pipe read")
        }
    }

    impl Write for PipeStream {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            unsupported("named pipe write")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl PipeServer {
        pub fn new(name: impl Into<String>) -> Self {
            Self { name: name.into() }
        }
        pub fn name(&self) -> &str {
            &self.name
        }
        pub fn accept(&mut self, _stop: &AtomicBool) -> io::Result<Option<PipeStream>> {
            unsupported("named pipe server")
        }
    }

    pub fn connect_pipe(_name: &str, _timeout: Duration) -> io::Result<PipeStream> {
        unsupported("named pipe client")
    }
}

pub use imp::{connect_pipe, PipeServer, PipeStream, PtyChild, PtyReader};

// ----------------------------------------------------------------
// Tests (pure parts; Windows behaviour is CI/真机, plan §8)
// ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_matches_registry() {
        assert_eq!(clamp_size(80, 24), (80, 24));
        assert_eq!(clamp_size(0, 0), (20, 8));
        assert_eq!(clamp_size(10_000, 10_000), (512, 256));
    }

    #[test]
    fn resolve_bare_name_uses_path_and_pathext_order() {
        let files = [
            r"C:\tools\pi.exe",
            r"C:\npm\pi.cmd",
            r"C:\npm\pi.ps1",
            r"C:\Windows\System32\cmd.exe",
        ];
        let exists = |c: &str| files.contains(&c);
        // First PATH directory wins even though .cmd is a
        // later PATHEXT entry than .exe.
        assert_eq!(
            resolve_program("pi", Some(r"C:\npm;C:\tools"), None, exists).as_deref(),
            Some(r"C:\npm\pi.cmd")
        );
        assert_eq!(
            resolve_program("pi", Some(r"C:\tools;C:\npm"), None, exists).as_deref(),
            Some(r"C:\tools\pi.exe")
        );
        // .ps1 is not in the default PATHEXT, but boss's
        // PATHEXT contains .PS1 and his pi is pi.ps1 only:
        // it resolves, and windows_command_line wraps it
        // in powershell -File (never bare CreateProcess).
        assert_eq!(
            resolve_program(
                "pi",
                Some(r"C:\npm"),
                Some(".COM;.EXE;.BAT;.CMD;.PS1"),
                |c| c == r"C:\npm\pi.ps1",
            )
            .as_deref(),
            Some(r"C:\npm\pi.ps1")
        );
        assert_eq!(
            resolve_program("pi.ps1", Some(r"C:\npm"), None, exists).as_deref(),
            Some(r"C:\npm\pi.ps1")
        );
        assert_eq!(
            resolve_program("cmd", Some(r"C:\Windows\System32"), None, exists).as_deref(),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        assert_eq!(resolve_program("nope", Some(r"C:\npm"), None, exists), None);
        assert_eq!(resolve_program("pi", None, None, exists), None);
        assert_eq!(resolve_program("  ", Some(r"C:\npm"), None, exists), None);
    }

    #[test]
    fn resolve_extensionless_shim_never_shadows_cmd_or_ps1() {
        // 真机 2027-01-02: pi's bin dir holds extensionless
        // `pi` (shell shim) beside pi.cmd/pi.ps1; resolving
        // the exact file made CreateProcess fail os 193.
        let trio = [r"C:\bin\pi", r"C:\bin\pi.cmd", r"C:\bin\pi.ps1"];
        let exists = |c: &str| trio.contains(&c);
        // Default PATHEXT: .cmd wins over appended .ps1.
        assert_eq!(
            resolve_program("pi", Some(r"C:\bin"), None, exists).as_deref(),
            Some(r"C:\bin\pi.cmd")
        );
        // PATHEXT listing .PS1 first is honoured.
        assert_eq!(
            resolve_program("pi", Some(r"C:\bin"), Some(".PS1;.CMD"), exists).as_deref(),
            Some(r"C:\bin\pi.ps1")
        );
        // ps1-only beside the shell shim, default PATHEXT
        // (no .PS1): still resolves to the wrapped ps1.
        let ps1_only = [r"C:\bin\pi", r"C:\bin\pi.ps1"];
        assert_eq!(
            resolve_program("pi", Some(r"C:\bin"), None, |c| ps1_only.contains(&c)).as_deref(),
            Some(r"C:\bin\pi.ps1")
        );
        // Extensionless in an earlier PATH dir does not
        // shadow a runnable shim in a later dir.
        let split = [r"C:\a\pi", r"C:\b\pi.cmd"];
        assert_eq!(
            resolve_program("pi", Some(r"C:\a;C:\b"), None, |c| split.contains(&c)).as_deref(),
            Some(r"C:\b\pi.cmd")
        );
        // Nothing but the extensionless file: last-resort
        // fallback keeps old behaviour instead of not-found.
        assert_eq!(
            resolve_program("pi", Some(r"C:\bin"), None, |c| c == r"C:\bin\pi").as_deref(),
            Some(r"C:\bin\pi")
        );
        // Explicit extensionless path: same preference.
        assert_eq!(
            resolve_program(r"C:\bin\pi", None, None, exists).as_deref(),
            Some(r"C:\bin\pi.cmd")
        );
    }

    #[test]
    fn resolve_quoted_and_empty_path_entries() {
        let exists = |c: &str| c == r"C:\Program Files\pi\pi.cmd";
        assert_eq!(
            resolve_program(
                "pi",
                Some(r#";"C:\Program Files\pi";"#),
                Some(".CMD"),
                exists,
            )
            .as_deref(),
            Some(r"C:\Program Files\pi\pi.cmd")
        );
    }

    #[test]
    fn resolve_explicit_path() {
        let exists = |c: &str| c == r"D:\bin\init.bat" || c == r"D:\bin\tool.exe";
        assert_eq!(
            resolve_program(r"D:\bin\init.bat", None, None, exists).as_deref(),
            Some(r"D:\bin\init.bat")
        );
        // Extensionless explicit path gets PATHEXT appended.
        assert_eq!(
            resolve_program(r"D:\bin\tool", None, None, exists).as_deref(),
            Some(r"D:\bin\tool.exe")
        );
        assert_eq!(resolve_program(r"D:\bin\missing", None, None, exists), None);
    }

    #[test]
    fn resolved_batch_program_gets_cmd_wrapper() {
        let launch = LaunchSpec::new("pi");
        let resolved = resolved_launch(&launch, r"C:\npm\pi.cmd");
        // No spaces: no quotes needed anywhere.
        assert_eq!(
            resolved.windows_command_line(),
            r"cmd.exe /d /c C:\npm\pi.cmd"
        );
        // Spaces: inner quotes plus one outer pair for /c.
        let resolved = resolved_launch(&launch, r"C:\Program Files\pi\pi.cmd");
        assert_eq!(
            resolved.windows_command_line(),
            r#"cmd.exe /d /c ""C:\Program Files\pi\pi.cmd"""#
        );
        let mut custom = LaunchSpec::new("cmd");
        custom.args_tail = "/k init.bat".into();
        let resolved = resolved_launch(&custom, r"C:\Windows\System32\cmd.exe");
        assert_eq!(
            resolved.windows_command_line(),
            r"C:\Windows\System32\cmd.exe /k init.bat"
        );
        // Resolved .ps1 shim gets the powershell wrapper.
        let resolved = resolved_launch(&launch, r"C:\Users\kizi\.pi\agent\bin\pi.ps1");
        assert_eq!(
            resolved.windows_command_line(),
            r"powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\Users\kizi\.pi\agent\bin\pi.ps1"
        );
    }

    #[test]
    fn env_block_overlay_wins_and_empty_deletes() {
        let base = vec![
            ("Path".to_string(), r"C:\old".to_string()),
            ("KEEP".to_string(), "1".to_string()),
            ("DROP".to_string(), "x".to_string()),
        ];
        let mut overlay = BTreeMap::new();
        overlay.insert("PATH".to_string(), r"C:\new".to_string());
        overlay.insert("DROP".to_string(), String::new());
        overlay.insert("ADDED".to_string(), "y".to_string());
        let block = env_block(base, &overlay);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "ADDED=y\0KEEP=1\0PATH=C:\\new\0\0");
    }

    #[test]
    fn sha256_known_vectors() {
        let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // 56-byte message: padding spills into a second block.
        assert_eq!(
            hex(sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn pipe_name_normalizes_home() {
        // Backslash USERPROFILE and Qt's forward-slash
        // homePath must hash identically.
        assert_eq!(
            pipe_name_for_home(r"C:\Users\boss"),
            pipe_name_for_home("C:/Users/boss/")
        );
        let name = pipe_name_for_home(r"C:\Users\boss");
        assert!(name.starts_with(r"\\.\pipe\syrr.RunnerQt.daemon."));
        assert_eq!(name.len(), r"\\.\pipe\syrr.RunnerQt.daemon.".len() + 12);
    }

    #[test]
    fn frame_roundtrip_and_caps() {
        let frame = Frame::json(FRAME_CMD, &serde_json::json!({"cmd": "x"}));
        let bytes = frame.encode().unwrap();
        let back = Frame::read(&mut bytes.as_slice()).unwrap();
        assert_eq!(back, frame);
        assert_eq!(back.decode_json().unwrap()["cmd"], "x");
        // Length 0 and over-cap lengths are rejected before
        // allocating the payload.
        assert!(Frame::read(&mut [0u8; 4].as_slice()).is_err());
        let huge = (MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(Frame::read(&mut huge.as_slice()).is_err());
        assert!(Frame {
            kind: 1,
            payload: vec![0; MAX_FRAME]
        }
        .encode()
        .is_err());
    }

    #[test]
    fn input_payload_roundtrip() {
        let payload = input_payload("own-1", b"ls\r").unwrap();
        let (session, data) = parse_input_payload(&payload).unwrap();
        assert_eq!(session, "own-1");
        assert_eq!(data, b"ls\r");
        assert!(parse_input_payload(&[5, 0, b'a']).is_err());
        assert!(parse_input_payload(&[]).is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn stubs_are_unsupported_not_panics() {
        assert_eq!(
            PtyChild::spawn(&LaunchSpec::new("cmd"), 80, 24)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        let mut server = PipeServer::new(default_pipe_name());
        assert_eq!(
            server.accept(&AtomicBool::new(true)).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            connect_pipe(&default_pipe_name(), std::time::Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }
}
