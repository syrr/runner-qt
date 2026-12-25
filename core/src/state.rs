//! Persisted identity/enrollment/pairings. One JSON file in the
//! per-user config dir (0600 on Unix). Never in the repo.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone)]
pub struct Pairing {
    pub client_private_key: String, // base64
    pub host_public_key: String,    // base64
    pub host_name: String,
}

fn default_true() -> bool { true }

#[derive(Serialize, Deserialize, Clone)]
pub struct State {
    /// X25519 identity private key (base64), generated on first run.
    pub identity_private_key: String,
    pub host_id: Option<String>,
    pub credential: Option<String>,
    pub account_username: Option<String>,
    pub account_display_name: Option<String>,
    #[serde(default)]
    pub pairings: HashMap<String, Pairing>,
    /// Prefer LAN/Tailscale direct routes, relay as fallback
    /// (Settings -> 连接, default on like desktop).
    #[serde(default = "default_true")]
    pub direct_enabled: bool,
    /// Connect to the local runnerd process as the 本机 node
    /// (Settings -> 连接, default on, connect-only).
    #[serde(default = "default_true")]
    pub local_enabled: bool,
    /// Delegate mode (scheme A): remote nodes come from the
    /// local runnerd's own remote_* client instead of our own
    /// hub enrollment/presence/companion channels. Default off;
    /// toggling takes full effect after restart (presence/host
    /// threads already running cannot be stopped).
    #[serde(default)]
    pub delegate_enabled: bool,
    /// Learned/manual direct endpoints + last-good route per node,
    /// keyed by relay host id (same key as `pairings`).
    #[serde(default)]
    pub routes: HashMap<String, crate::route::NodeRoutes>,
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
            identity_private_key: String::new(),
            host_id: None,
            credential: None,
            account_username: None,
            account_display_name: None,
            pairings: HashMap::new(),
            direct_enabled: true,
            local_enabled: true,
            delegate_enabled: false,
            routes: HashMap::new(),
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
    pub fn load() -> Self {
        Self::load_from(&state_path())
    }

    /// Only a genuinely missing file initializes fresh state.
    /// A read or parse failure keeps the original file byte
    /// for byte (it may still hold a recoverable identity /
    /// pairings), blocks later saves from overwriting it, and
    /// records the error for rq_init to surface (#1).
    pub fn load_from(path: &std::path::Path) -> Self {
        let mut state = match std::fs::read(path) {
            Ok(data) => match serde_json::from_slice::<State>(&data) {
                Ok(state) => state,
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
        if state.identity_private_key.is_empty() {
            state.identity_private_key =
                B64.encode(crate::random_bytes(32));
            if !state.save_blocked {
                if let Err(e) = state.save_to(path) {
                    state.load_error = Some(e);
                }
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
    /// the identity/pairings. Failures are reported, and the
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
    pub fn identity_private(&self) -> Vec<u8> {
        B64.decode(&self.identity_private_key).unwrap_or_default()
    }
    pub fn identity_public(&self) -> Vec<u8> {
        crate::x25519_public(&self.identity_private())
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
    fn missing_file_initializes_and_persists() {
        let dir = temp_dir("missing");
        let path = dir.join("state.json");
        let state = State::load_from(&path);
        assert!(!state.identity_private_key.is_empty());
        assert!(state.load_error.is_none());
        let again = State::load_from(&path);
        assert_eq!(again.identity_private_key,
                   state.identity_private_key);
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
        // A later save (pairing learned, settings toggled...)
        // must not overwrite the recoverable original.
        state.credential = Some("cred".into());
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
        state.account_username = Some("boss".into());
        state.save_to(&path).unwrap();
        let again = State::load_from(&path);
        assert_eq!(again.account_username.as_deref(), Some("boss"));
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy()
                        .contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delegate_defaults_off_and_roundtrips() {
        let old: State = serde_json::from_str(
            r#"{"identity_private_key":"abc"}"#).unwrap();
        assert!(!old.delegate_enabled);
        let mut on = State::default();
        on.delegate_enabled = true;
        let back: State = serde_json::from_slice(
            &serde_json::to_vec(&on).unwrap()).unwrap();
        assert!(back.delegate_enabled);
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
