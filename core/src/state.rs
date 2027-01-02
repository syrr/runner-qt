//! Persisted RunnerQt settings. One JSON file in the per-user
//! config dir (0600 on Unix). Never in the repo.
//!
//! Two modes only (boss 2027-01-02): builtin daemon
//! (local + remote both own, companion host on, official
//! relay only) or official daemon (local + remote both
//! delegate). The three persisted fields below are kept
//! for compatibility but normalized to one mode on load
//! (see `State::normalize_mode`). Legacy companion fields
//! (identity,
//! credential, pairings, routes, direct/delegate toggles) are
//! recognised on load only so they can be stripped by
//! migration; they are never read or used.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

fn default_true() -> bool { true }

/// Tolerant bool: a wrong-typed hand-edited value degrades
/// to false instead of failing the whole file (cf. Backend).
fn de_tolerant_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where D: serde::Deserializer<'de> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_bool().unwrap_or(false))
}

/// Tolerant string: wrong-typed values degrade to empty.
fn de_tolerant_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where D: serde::Deserializer<'de> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().unwrap_or("").to_string())
}

/// Which daemon serves the 本机 node (own-daemon P3).
/// `Official` (default) is the pre-existing behaviour byte
/// for byte: local sessions + delegate remote both ride the
/// official runnerd pipe. `Own` routes host "local" to
/// runner-qt's own `--daemon` over its pipe (own_client.rs);
/// remote nodes still delegate through the official runnerd
/// until the companion host/client driver lands, so switching
/// never silently drops remote access. Persisted here (core
/// state.json, authoritative at startup before Qt can push
/// anything) and mirrored to QSettings `backend/mode` by Qt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Official,
    Own,
}

impl Backend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Backend::Official => "official",
            Backend::Own => "own",
        }
    }
    /// Unknown/absent values degrade to Official: a typo in a
    /// hand-edited state file must not brick the 本机 node or
    /// block saves (cf. the #1 corrupt-state guard).
    pub fn parse(s: &str) -> Backend {
        match s {
            "own" => Backend::Own,
            _ => Backend::Official,
        }
    }
}

impl Serialize for Backend {
    fn serialize<S: serde::Serializer>(
        &self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Backend {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D) -> Result<Self, D::Error> {
        // Tolerant: any non-string / unknown value is
        // Official rather than a whole-file parse failure.
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(Backend::parse(value.as_str().unwrap_or("")))
    }
}

const LEGACY_COMPANION_KEYS: &[&str] = &[
    "identity_private_key", "host_id", "credential",
    "account_username", "account_display_name", "pairings",
    "direct_enabled", "delegate_enabled", "routes",
];

#[derive(Serialize, Deserialize, Clone)]
pub struct State {
    /// Show/serve the local runnerd process as the 本机 node
    /// (Settings -> 账户, default on, connect-only). Turning it
    /// off does not stop delegate remote access: both ride the
    /// same local pipe, remote nodes are the official Runner's.
    #[serde(default = "default_true")]
    pub local_enabled: bool,
    /// 本机 backend: derived from the mode (builtin = Own,
    /// official = Official). Kept as a field so older
    /// builds/scripts reading state.json keep working.
    #[serde(default)]
    pub backend: Backend,
    /// Remote backend: same derivation as `backend`; the
    /// two are never independent any more.
    #[serde(default)]
    pub remote_backend: Backend,
    /// Own companion host in the own daemon: on in builtin
    /// mode, off in official mode (no Settings toggle).
    /// Read by own_host::maybe_start at daemon start;
    /// RQ_COMPANION=1/0 overrides for tests.
    #[serde(default, deserialize_with = "de_tolerant_bool")]
    pub companion_enabled: bool,
    /// Companion direct listen address. Hidden setting:
    /// official relay only for now (boss 2027-01-02), so
    /// normalization clears this; RQ_COMPANION_DIRECT can
    /// still override at daemon start for tests.
    #[serde(default, deserialize_with = "de_tolerant_string")]
    pub companion_direct: String,
    /// Set when the on-disk file existed but could not be read
    /// or parsed (#1): the original file must never be
    /// overwritten by a later save, so persistence is blocked
    /// for this run and the error is surfaced to the user.
    #[serde(skip)]
    pub save_blocked: bool,
    #[serde(skip)]
    pub load_error: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            local_enabled: true,
            backend: Backend::Official,
            remote_backend: Backend::Official,
            companion_enabled: false,
            companion_direct: String::new(),
            save_blocked: false,
            load_error: None,
        }
    }
}

pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUNNER_QT_STATE") { return PathBuf::from(p); }
    #[cfg(windows)]
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    #[cfg(not(windows))]
    let base = std::env::var("XDG_CONFIG_HOME")
        .unwrap_or_else(|_| format!("{}/.config", std::env::var("HOME").unwrap_or_else(|_| ".".into())));
    PathBuf::from(base).join("RunnerQt").join("state.json")
}

impl State {
    /// The one mode (boss 2027-01-02): builtin when either
    /// backend was own or the companion host was enabled
    /// (the pre-simplification way to serve this machine
    /// to other devices -- e.g. registered + companion on
    /// with both backends still official must not silently
    /// go offline on upgrade). Otherwise official, which
    /// is every untouched install's default.
    pub fn builtin_mode(&self) -> bool {
        self.backend == Backend::Own
            || self.remote_backend == Backend::Own
            || self.companion_enabled
    }

    /// Apply a mode to the three persisted fields. Builtin:
    /// local + remote own, companion host on, relay only
    /// (direct cleared). Official: both delegate,
    /// companion host off. Enrollment/pairings live in the
    /// identity store, untouched by mode switches.
    pub fn apply_mode(&mut self, builtin: bool) {
        let backend = if builtin {
            Backend::Own
        } else {
            Backend::Official
        };
        self.backend = backend;
        self.remote_backend = backend;
        self.companion_enabled = builtin;
        self.companion_direct.clear();
    }

    /// Normalize a loaded (possibly pre-simplification,
    /// mixed) state to one mode; returns true when any
    /// field changed so the caller can persist it.
    pub fn normalize_mode(&mut self) -> bool {
        let before = (self.backend, self.remote_backend,
                      self.companion_enabled,
                      self.companion_direct.clone());
        let builtin = self.builtin_mode();
        self.apply_mode(builtin);
        before != (self.backend, self.remote_backend,
                   self.companion_enabled,
                   self.companion_direct.clone())
    }

    pub fn load() -> Self {
        Self::load_from(&state_path())
    }

    /// A missing file yields defaults (nothing is written
    /// until a setting changes). A read or parse failure keeps
    /// the original file byte for byte, blocks later saves
    /// from overwriting it, and records the error for rq_init
    /// to surface (#1).
    pub fn load_from(path: &std::path::Path) -> Self {
        let mut legacy_companion = false;
        let mut state = match std::fs::read(path) {
            Ok(data) => match serde_json::from_slice::<State>(&data) {
                Ok(state) => {
                    // Detect (never use) legacy companion
                    // identity/credential/pairings so migration
                    // below strips them from disk. The old hub
                    // device itself is account management and
                    // stays for the official Runner to remove.
                    if let Ok(value) =
                        serde_json::from_slice::<serde_json::Value>(&data)
                    {
                        if let Some(obj) = value.as_object() {
                            legacy_companion = LEGACY_COMPANION_KEYS
                                .iter().any(|k| obj.contains_key(*k));
                        }
                    }
                    state
                }
                Err(e) => {
                    let mut state = State::default();
                    state.save_blocked = true;
                    state.load_error = Some(format!(
                        "状态文件损坏，已保留原文件且本轮不保存：{}（{e}）",
                        path.display()));
                    state
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                State::default()
            }
            Err(e) => {
                let mut state = State::default();
                state.save_blocked = true;
                state.load_error = Some(format!(
                    "状态文件读取失败，已保留原文件且本轮不保存：{}（{e}）",
                    path.display()));
                state
            }
        };
        // Two-mode normalization (boss 2027-01-02): a mixed
        // pre-simplification state (either backend own, or
        // companion host on) becomes builtin; untouched
        // official stays official. Persist once so the GUI,
        // the daemon and older scripts all read one mode.
        let mode_changed = !state.save_blocked
            && state.normalize_mode();
        if (legacy_companion || mode_changed)
            && !state.save_blocked {
            if let Err(e) = state.save_to(path) {
                state.load_error = Some(e);
            }
        }
        state
    }

    pub fn save(&self) {
        if let Err(e) = self.save_to(&state_path()) {
            crate::emit(serde_json::json!({
                "event": "error", "host": "", "tag": "state",
                "message": e,
            }));
        }
    }

    /// Atomic replace: write a temp file in the same
    /// directory, flush it, then rename over the target, so
    /// an interrupted write never truncates the only copy of
    /// the settings. Failures are reported, and the
    /// original file is left untouched.
    pub fn save_to(&self, path: &std::path::Path) -> Result<(), String> {
        if self.save_blocked {
            return Err(self.load_error.clone().unwrap_or_else(|| {
                "状态文件不可写，已保留原文件".into()
            }));
        }
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("状态序列化失败：{e}"))?;
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty())
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("状态目录创建失败：{}（{e}）", dir.display()))?;
        static COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".state.json.tmp-{}-{seq}", std::process::id()));
        let write_tmp = || -> Result<(), String> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("状态临时文件创建失败：{e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(
                    std::fs::Permissions::from_mode(0o600));
            }
            f.write_all(&data)
                .map_err(|e| format!("状态写入失败：{e}"))?;
            f.sync_all().map_err(|e| format!("状态落盘失败：{e}"))?;
            Ok(())
        };
        if let Err(e) = write_tmp() {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("状态文件替换失败，已保留原文件：{}（{e}）",
                    path.display())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-state-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_defaults_local_on() {
        let dir = temp_dir("missing");
        let path = dir.join("state.json");
        let state = State::load_from(&path);
        assert!(state.local_enabled);
        assert!(state.load_error.is_none());
        let again = State::load_from(&path);
        assert!(again.local_enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_json_is_preserved_and_save_blocked() {
        let dir = temp_dir("truncated");
        let path = dir.join("state.json");
        let original = br#"{"identity_private_key":"abc","pairings":{"h1":"#;
        std::fs::write(&path, original).unwrap();
        let mut state = State::load_from(&path);
        assert!(state.save_blocked);
        assert!(state.load_error.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // A later save (settings toggled...)
        // must not overwrite the recoverable original.
        state.local_enabled = false;
        assert!(state.save_to(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_path_is_preserved_and_save_blocked() {
        let dir = temp_dir("unreadable");
        // A directory where the file should be: read fails with
        // something other than NotFound on every platform.
        let path = dir.join("state.json");
        std::fs::create_dir_all(&path).unwrap();
        let state = State::load_from(&path);
        assert!(state.save_blocked);
        assert!(state.load_error.is_some());
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp() {
        let dir = temp_dir("atomic");
        let path = dir.join("state.json");
        let mut state = State::load_from(&path);
        state.local_enabled = false;
        state.save_to(&path).unwrap();
        let again = State::load_from(&path);
        assert!(!again.local_enabled);
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy()
                        .contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_companion_state_is_stripped_on_load() {
        let dir = temp_dir("legacy");
        let path = dir.join("state.json");
        std::fs::write(&path, br#"{
            "identity_private_key":"secret-id",
            "host_id":"7","credential":"secret-cred",
            "account_username":"boss",
            "pairings":{"h":{"client_private_key":"k",
                             "host_public_key":"p",
                             "host_name":"srv"}},
            "direct_enabled":true,"local_enabled":false,
            "delegate_enabled":false,
            "routes":{"h":{}}
        }"#).unwrap();
        let state = State::load_from(&path);
        // Local preference survives; companion identity does not.
        assert!(!state.local_enabled);
        assert!(state.load_error.is_none());
        let text = std::fs::read_to_string(&path).unwrap();
        for gone in ["identity_private_key", "credential",
                     "pairings", "delegate_enabled",
                     "direct_enabled", "routes", "secret"] {
            assert!(!text.contains(gone), "{gone} survived: {text}");
        }
        assert!(text.contains("\"local_enabled\": false"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_defaults_official_and_roundtrips() {
        let dir = temp_dir("backend");
        let path = dir.join("state.json");
        // Missing file / missing key: official (existing
        // behaviour unchanged for every current install).
        assert_eq!(State::load_from(&path).backend,
                   Backend::Official);
        std::fs::write(&path, br#"{"local_enabled":true}"#)
            .unwrap();
        assert_eq!(State::load_from(&path).backend,
                   Backend::Official);
        let mut state = State::load_from(&path);
        state.backend = Backend::Own;
        state.save_to(&path).unwrap();
        assert_eq!(State::load_from(&path).backend, Backend::Own);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"backend\": \"own\""), "{text}");
        // Unknown / wrong-typed values degrade to official,
        // never a corrupt-state save block.
        for bad in [r#"{"backend":"bogus"}"#,
                    r#"{"backend":7}"#, r#"{"backend":null}"#] {
            std::fs::write(&path, bad).unwrap();
            let state = State::load_from(&path);
            assert_eq!(state.backend, Backend::Official, "{bad}");
            assert!(!state.save_blocked, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn companion_defaults_off_and_roundtrips() {
        let dir = temp_dir("companion");
        let path = dir.join("state.json");
        // Missing file / missing keys: off, no direct
        // listener (existing installs unchanged).
        let state = State::load_from(&path);
        assert!(!state.companion_enabled);
        assert_eq!(state.companion_direct, "");
        std::fs::write(&path, br#"{"local_enabled":true}"#)
            .unwrap();
        let state = State::load_from(&path);
        assert!(!state.companion_enabled);
        assert_eq!(state.companion_direct, "");
        // Companion on (pre-simplification) migrates to
        // builtin mode on load: both backends own, direct
        // cleared (official relay only), persisted.
        let mut state = State::load_from(&path);
        state.companion_enabled = true;
        state.companion_direct = "0.0.0.0:41920".into();
        state.save_to(&path).unwrap();
        let again = State::load_from(&path);
        assert!(again.builtin_mode());
        assert!(again.companion_enabled);
        assert_eq!(again.backend, Backend::Own);
        assert_eq!(again.remote_backend, Backend::Own);
        assert_eq!(again.companion_direct, "");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"companion_enabled\": true"),
                "{text}");
        assert!(!text.contains("41920"), "{text}");
        // Wrong-typed values degrade to off/empty, never a
        // corrupt-state save block.
        for bad in [
            r#"{"companion_enabled":"yes","companion_direct":7}"#,
            r#"{"companion_enabled":null,"companion_direct":null}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            let state = State::load_from(&path);
            assert!(!state.companion_enabled, "{bad}");
            assert_eq!(state.companion_direct, "", "{bad}");
            assert!(!state.save_blocked, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_migration_two_modes_only() {
        let dir = temp_dir("mode");
        let path = dir.join("state.json");
        // Untouched official stays official, file not
        // rewritten into builtin.
        std::fs::write(&path, br#"{"local_enabled":true}"#)
            .unwrap();
        let state = State::load_from(&path);
        assert!(!state.builtin_mode());
        assert_eq!(state.backend, Backend::Official);
        assert_eq!(state.remote_backend, Backend::Official);
        assert!(!state.companion_enabled);
        // Either backend own (mixed old state) -> builtin:
        // both own, companion on, direct cleared, persisted.
        for mixed in [
            r#"{"backend":"own"}"#,
            r#"{"remote_backend":"own"}"#,
            r#"{"backend":"own","remote_backend":"official","companion_direct":"0.0.0.0:41920"}"#,
            r#"{"companion_enabled":true}"#,
        ] {
            std::fs::write(&path, mixed).unwrap();
            let state = State::load_from(&path);
            assert!(state.builtin_mode(), "{mixed}");
            assert_eq!(state.backend, Backend::Own, "{mixed}");
            assert_eq!(state.remote_backend, Backend::Own,
                       "{mixed}");
            assert!(state.companion_enabled, "{mixed}");
            assert_eq!(state.companion_direct, "", "{mixed}");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("\"backend\": \"own\""),
                    "{mixed}: {text}");
            assert!(text.contains(
                "\"remote_backend\": \"own\""), "{mixed}: {text}");
        }
        // apply_mode official turns companion off again;
        // enrollment/pairings are not in this file at all.
        let mut state = State::load_from(&path);
        state.apply_mode(false);
        assert!(!state.builtin_mode());
        assert!(!state.companion_enabled);
        state.save_to(&path).unwrap();
        assert!(!State::load_from(&path).builtin_mode());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_reports_and_keeps_original() {
        let dir = temp_dir("savefail");
        // Parent component is a regular file: temp creation
        // under it must fail and be reported, not swallowed.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("state.json");
        let state = State::default();
        assert!(state.save_to(&path).is_err());
        assert_eq!(std::fs::read(&blocker).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
