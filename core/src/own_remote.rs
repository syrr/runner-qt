//! P2 remote wiring: daemon-side adapter between the rq
//! JSON command/event shapes the GUI already speaks over
//! the own-daemon pipe and [`crate::companion_client`].
//!
//! Ownership: the own daemon is the single writer of the
//! identity store. [`IdentityClientStore`] adapts the
//! shared `Arc<Mutex<IdentityStore>>` (the same one the
//! companion host uses, see own_host.rs) to the driver's
//! [`ClientStore`] boundary -- enrollment credential and
//! per-host client keys live in the identity store, local
//! directory rows (learned/manual endpoints, route
//! policy) in a `remote-computers.json` sidecar beside it,
//! written atomically. The GUI never opens either file.
//!
//! Commands arrive as existing rq JSON with
//! `host = <fingerprint>` (daemon_runtime dispatches
//! non-local hosts here); events leave through
//! [`Runtime::broadcast_event`] in the same rq shapes
//! (`ClientEvent::to_json`, with the nodes event enriched
//! with the account/localEnabled fields the delegate
//! directory event carries, and catalog results reshaped
//! to `hostCatalog` like local.rs does).

use crate::companion_client::{
    ClientCommand, ClientError, ClientEvent, ClientResult, ClientStore,
    CompanionClient, CompanionClientConfig, CompanionEventSink,
    DesiredAttach, LocalComputer, StoredClientKey,
};
use crate::crypto::StaticKeypair;
use crate::daemon_runtime::{RemoteBackend, Runtime};
use crate::hub::{
    ActionRequest, ComputerRoutePolicy, Endpoint, Fingerprint, HostInfo,
    LearnedEndpoint, Origin, RouteKind,
};
use crate::identity_store::IdentityStore;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn store_err(message: impl Into<String>) -> ClientError {
    ClientError::Store(message.into())
}

// ---------------------------------------------------------------------
// ClientStore adapter: identity store + local-computers sidecar
// ---------------------------------------------------------------------

pub const LOCAL_COMPUTERS_FILE: &str = "remote-computers.json";
const LOCAL_COMPUTERS_FORMAT: &str = "runner-qt-remote-computers";
const LOCAL_COMPUTERS_VERSION: u64 = 1;

struct LocalsState {
    rows: BTreeMap<Fingerprint, LocalComputer>,
    loaded: bool,
    /// The sidecar existed but could not be parsed: reads
    /// and writes fail rather than overwriting data that
    /// may be recoverable by hand.
    load_error: Option<String>,
}

/// [`ClientStore`] over the daemon-owned identity store.
/// Local directory rows persist to a JSON sidecar in the
/// store directory (atomic tmp + fsync + rename).
pub struct IdentityClientStore {
    identity: Arc<Mutex<IdentityStore>>,
    dir: PathBuf,
    locals: Mutex<LocalsState>,
}

impl IdentityClientStore {
    pub fn new(identity: Arc<Mutex<IdentityStore>>, dir: PathBuf) -> Self {
        Self {
            identity,
            dir,
            locals: Mutex::new(LocalsState {
                rows: BTreeMap::new(),
                loaded: false,
                load_error: None,
            }),
        }
    }

    fn sidecar_path(&self) -> PathBuf {
        self.dir.join(LOCAL_COMPUTERS_FILE)
    }

    /// Load the sidecar once. Caller holds `locals`.
    fn ensure_loaded(&self, state: &mut LocalsState) -> ClientResult<()> {
        if state.loaded {
            return match &state.load_error {
                Some(e) => Err(store_err(e.clone())),
                None => Ok(()),
            };
        }
        state.loaded = true;
        let path = self.sidecar_path();
        match std::fs::read(&path) {
            Ok(data) => match parse_local_computers(&data) {
                Ok(rows) => {
                    state.rows = rows;
                    Ok(())
                }
                Err(reason) => {
                    let message = format!(
                        "{} 损坏（{reason}），已保留原文件，远程节点本地数据不可用",
                        path.display()
                    );
                    eprintln!("[runner-qt remote] {message}");
                    state.load_error = Some(message.clone());
                    Err(store_err(message))
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => {
                let message = format!("读取 {} 失败：{e}", path.display());
                state.load_error = Some(message.clone());
                Err(store_err(message))
            }
        }
    }

    /// Persist `rows` atomically; the in-memory map only
    /// swaps in after the write lands, so a failed save
    /// leaves memory and disk agreeing on the old rows.
    fn persist_locals(
        &self,
        state: &mut LocalsState,
        rows: BTreeMap<Fingerprint, LocalComputer>,
    ) -> ClientResult<()> {
        let text = local_computers_to_json(&rows);
        write_atomic(&self.sidecar_path(), text.as_bytes())
            .map_err(|e| store_err(format!("保存远程节点本地数据失败：{e}")))?;
        state.rows = rows;
        Ok(())
    }
}

impl ClientStore for IdentityClientStore {
    fn credential(
        &self,
        origin: &Origin,
    ) -> ClientResult<Option<Zeroizing<String>>> {
        let store = self.identity.lock().unwrap();
        // Gate on activation, mirroring upstream signed_in:
        // before the first relay-host welcome the hub
        // rejects this credential (directory 401 on boss
        // HP, 2027-01-02), so report the actionable state
        // instead of spending it. Paused-after-activation
        // still counts (upstream includes Paused).
        if let Some(enr) = store.enrollment() {
            if enr.origin == *origin && !enr.activated {
                return Err(ClientError::NotActivated);
            }
        }
        Ok(store.credential_for_origin(origin))
    }

    fn client_key(
        &self,
        host: &Fingerprint,
    ) -> ClientResult<Option<StoredClientKey>> {
        let store = self.identity.lock().unwrap();
        let Some(view) = store.client_key(host) else {
            return Ok(None);
        };
        let Some(private_key) = store.client_private_key(host) else {
            return Ok(None);
        };
        Ok(Some(StoredClientKey {
            host_fingerprint: view.host_fingerprint,
            pinned_host_public_key: view.pinned_host_public_key,
            private_key,
            device_name: view.name.unwrap_or_else(|| "RunnerQt".into()),
            paired_at: None,
        }))
    }

    fn store_client_key(&self, key: &StoredClientKey) -> ClientResult<()> {
        // The identity store derives the fingerprint from
        // the pinned key; refuse a mismatched pair instead
        // of silently filing the key under another host.
        if crate::crypto::fingerprint_of(&key.pinned_host_public_key)
            != key.host_fingerprint
        {
            return Err(store_err(
                "client key fingerprint does not match pinned host key",
            ));
        }
        let keypair = StaticKeypair {
            private: key.private_key.clone(),
            public: key.public_key(),
        };
        let name = if key.device_name.is_empty()
            || key.device_name.chars().count() > 256
            || key.device_name.chars().any(|c| c.is_control())
        {
            None
        } else {
            Some(key.device_name.as_str())
        };
        self.identity
            .lock()
            .unwrap()
            .store_client_key(
                &keypair,
                key.pinned_host_public_key,
                name,
                now_secs(),
            )
            .map(|_| ())
            .map_err(|e| store_err(e.to_string()))
    }

    fn remove_client_key(&self, host: &Fingerprint) -> ClientResult<()> {
        self.identity
            .lock()
            .unwrap()
            .revoke_client_key(host, now_secs())
            .map(|_| ())
            .map_err(|e| store_err(e.to_string()))
    }

    fn paired_fingerprints(&self) -> ClientResult<BTreeSet<Fingerprint>> {
        Ok(self
            .identity
            .lock()
            .unwrap()
            .client_keys()
            .into_iter()
            .map(|k| k.host_fingerprint)
            .collect())
    }

    fn local_computers(&self) -> ClientResult<Vec<LocalComputer>> {
        let mut state = self.locals.lock().unwrap();
        self.ensure_loaded(&mut state)?;
        Ok(state.rows.values().cloned().collect())
    }

    fn save_local_computer(
        &self,
        computer: &LocalComputer,
    ) -> ClientResult<()> {
        let mut state = self.locals.lock().unwrap();
        self.ensure_loaded(&mut state)?;
        let mut rows = state.rows.clone();
        rows.insert(computer.fingerprint.clone(), computer.clone());
        self.persist_locals(&mut state, rows)
    }

    fn remove_local_computer(&self, host: &Fingerprint) -> ClientResult<()> {
        let mut state = self.locals.lock().unwrap();
        self.ensure_loaded(&mut state)?;
        if !state.rows.contains_key(host) {
            return Ok(());
        }
        let mut rows = state.rows.clone();
        rows.remove(host);
        self.persist_locals(&mut state, rows)
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    static SEQ: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        path.display(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write_tmp = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(data)?;
        file.sync_all()
    };
    if let Err(e) = write_tmp().and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

// ---- sidecar JSON shapes ----

fn route_kind_str(route: RouteKind) -> &'static str {
    match route {
        RouteKind::Lan => "lan",
        RouteKind::Tailscale => "tailscale",
        RouteKind::Relay => "relay",
    }
}

fn parse_route_kind(s: &str) -> Option<RouteKind> {
    match s {
        "lan" => Some(RouteKind::Lan),
        "tailscale" => Some(RouteKind::Tailscale),
        "relay" => Some(RouteKind::Relay),
        _ => None,
    }
}

fn learned_to_json(learned: &LearnedEndpoint) -> Value {
    json!({
        "endpoint": learned.endpoint.as_ref().map(|e| e.to_json()),
        "autoLearned": learned.auto_learned,
    })
}

fn learned_from_json(value: &Value) -> Result<LearnedEndpoint, String> {
    let endpoint = match value.get("endpoint") {
        Some(v) if !v.is_null() => Some(
            Endpoint::from_json(v)
                .map_err(|e| format!("bad endpoint: {e}"))?,
        ),
        _ => None,
    };
    Ok(LearnedEndpoint {
        endpoint,
        auto_learned: value["autoLearned"].as_bool().unwrap_or(true),
    })
}

fn local_computer_to_json(computer: &LocalComputer) -> Value {
    json!({
        "fingerprint": computer.fingerprint.as_str(),
        "name": computer.name,
        "info": computer.info.as_ref().map(|i| i.to_json()),
        "lan": learned_to_json(&computer.lan),
        "tailscale": learned_to_json(&computer.tailscale),
        "relayHostId": computer.relay_host_id,
        "relayOrigin": computer.relay_origin.as_ref()
            .map(|o| o.as_str()),
        "routeOverride": computer.route_override.as_ref().map(|p| json!({
            "useDefault": p.use_default,
            "order": p.order.iter().map(|r| route_kind_str(*r))
                .collect::<Vec<_>>(),
            "disabled": p.disabled.iter().map(|r| route_kind_str(*r))
                .collect::<Vec<_>>(),
        })),
        "pairedAt": computer.paired_at,
        "lastSeenAt": computer.last_seen_at,
    })
}

fn local_computer_from_json(value: &Value) -> Result<LocalComputer, String> {
    let fingerprint = value["fingerprint"]
        .as_str()
        .ok_or("missing fingerprint")?;
    let fingerprint = Fingerprint::parse(fingerprint)
        .map_err(|e| format!("bad fingerprint: {e}"))?;
    let info = match value.get("info") {
        Some(v) if !v.is_null() => {
            Some(HostInfo::from_json(v).map_err(|e| format!("bad info: {e}"))?)
        }
        _ => None,
    };
    let relay_origin = match value["relayOrigin"].as_str() {
        Some(s) if !s.is_empty() => {
            Some(Origin::parse(s).map_err(|e| format!("bad relayOrigin: {e}"))?)
        }
        _ => None,
    };
    let route_override = match value.get("routeOverride") {
        Some(v) if !v.is_null() => {
            let routes = |key: &str| -> Result<Vec<RouteKind>, String> {
                let mut out = Vec::new();
                if let Some(list) = v[key].as_array() {
                    for item in list {
                        let s = item.as_str().unwrap_or("");
                        out.push(
                            parse_route_kind(s)
                                .ok_or_else(|| format!("bad route {s:?}"))?,
                        );
                    }
                }
                Ok(out)
            };
            Some(ComputerRoutePolicy {
                use_default: v["useDefault"].as_bool().unwrap_or(true),
                order: routes("order")?,
                disabled: routes("disabled")?.into_iter().collect(),
            })
        }
        _ => None,
    };
    Ok(LocalComputer {
        fingerprint,
        name: value["name"].as_str().unwrap_or("").to_string(),
        info,
        lan: learned_from_json(&value["lan"])?,
        tailscale: learned_from_json(&value["tailscale"])?,
        relay_host_id: value["relayHostId"].as_u64(),
        relay_origin,
        route_override,
        paired_at: value["pairedAt"].as_str().map(str::to_string),
        last_seen_at: value["lastSeenAt"].as_str().map(str::to_string),
    })
}

fn local_computers_to_json(
    rows: &BTreeMap<Fingerprint, LocalComputer>,
) -> String {
    let computers: Vec<Value> =
        rows.values().map(local_computer_to_json).collect();
    let mut text = serde_json::to_string_pretty(&json!({
        "format": LOCAL_COMPUTERS_FORMAT,
        "version": LOCAL_COMPUTERS_VERSION,
        "computers": computers,
    }))
    .unwrap_or_else(|_| "{}".into());
    text.push('\n');
    text
}

fn parse_local_computers(
    data: &[u8],
) -> Result<BTreeMap<Fingerprint, LocalComputer>, String> {
    let value: Value =
        serde_json::from_slice(data).map_err(|e| format!("invalid JSON: {e}"))?;
    // Envelope {"format","version","computers":[...]}; a
    // bare array is accepted too (hand-written files).
    let computers = match &value {
        Value::Array(_) => value.clone(),
        Value::Object(map) => {
            if let Some(format) = map.get("format").and_then(Value::as_str) {
                if format != LOCAL_COMPUTERS_FORMAT {
                    return Err(format!("unknown format {format:?}"));
                }
            }
            if let Some(version) = map.get("version").and_then(Value::as_u64) {
                if version > LOCAL_COMPUTERS_VERSION {
                    return Err(format!("unsupported version {version}"));
                }
            }
            map.get("computers")
                .cloned()
                .ok_or_else(|| "missing computers array".to_string())?
        }
        _ => return Err("top level is not an object or array".into()),
    };
    let list = computers
        .as_array()
        .ok_or_else(|| "computers is not an array".to_string())?;
    let mut rows = BTreeMap::new();
    for item in list {
        let computer = local_computer_from_json(item)?;
        rows.insert(computer.fingerprint.clone(), computer);
    }
    Ok(rows)
}

// ---------------------------------------------------------------------
// rq command -> ClientCommand translation
// ---------------------------------------------------------------------

fn parse_host(cmd: &Value) -> Result<Fingerprint, String> {
    let host = cmd["host"].as_str().unwrap_or("");
    Fingerprint::parse(host)
        .or_else(|_| Fingerprint::from_compact_hex(host))
        .map_err(|_| format!("远程节点 id 不是有效指纹：{host}"))
}

fn opt_field(cmd: &Value, key: &str) -> Option<String> {
    cmd[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Translate one rq JSON command (host = fingerprint) to
/// the driver command. Pure, so the mapping is unit
/// tested without a channel. `refreshNodes` is handled by
/// daemon_runtime (directory refresh + local overview)
/// and never reaches here.
pub fn translate_command(cmd: &Value) -> Result<ClientCommand, String> {
    let name = cmd["cmd"].as_str().unwrap_or("");
    let session = cmd["session"].as_str().unwrap_or("").to_string();
    let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
    let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
    // Link pairing carries no host field; everything else
    // is addressed by fingerprint.
    if name == "pair" {
        if let Some(link) = opt_field(cmd, "link")
            .or_else(|| opt_field(cmd, "uri"))
        {
            return Ok(ClientCommand::PairLink { uri: link });
        }
    }
    let host = parse_host(cmd)?;
    let action = |action: ActionRequest, tag: &str| ClientCommand::Action {
        host: host.clone(),
        action,
        tag: Some(tag.to_string()),
    };
    Ok(match name {
        "connect" => ClientCommand::Connect { host },
        "disconnect" => ClientCommand::Disconnect { host },
        "pair" => {
            let pin = cmd["pin"].as_str().unwrap_or("");
            if pin.is_empty() {
                return Err("pair 缺少 PIN".into());
            }
            ClientCommand::PairPin {
                host,
                pin: pin.to_string(),
            }
        }
        "unpair" => ClientCommand::ForgetHost { host },
        "fetchCatalog" => action(ActionRequest::Catalog, "catalog"),
        "openSession" => {
            let mut attach = DesiredAttach::new(session, cols, rows);
            attach.history = cmd["history"].as_u64();
            attach.cell_width = cmd["cellWidth"].as_u64();
            attach.cell_height = cmd["cellHeight"].as_u64();
            ClientCommand::Attach { host, attach }
        }
        "closeSession" => ClientCommand::Detach { host, session },
        "resize" => ClientCommand::Viewport {
            host,
            session,
            cols,
            rows,
            take_control: false,
        },
        "takeControl" => ClientCommand::Viewport {
            host,
            session,
            cols,
            rows,
            take_control: true,
        },
        "input" => {
            use base64::{engine::general_purpose::STANDARD as B64, Engine};
            let data = cmd["data"]
                .as_str()
                .and_then(|d| B64.decode(d).ok())
                .unwrap_or_default();
            ClientCommand::Input {
                host,
                session,
                data,
            }
        }
        "createChat" => action(
            ActionRequest::StartChat {
                role: opt_field(cmd, "role"),
                runtime: Some(
                    opt_field(cmd, "runtime")
                        .unwrap_or_else(|| "pi".into()),
                ),
                model: opt_field(cmd, "model"),
                effort: opt_field(cmd, "effort"),
                speed: opt_field(cmd, "speed"),
                project: opt_field(cmd, "project"),
                cwd: opt_field(cmd, "cwd"),
                cols,
                rows,
            },
            "startChat",
        ),
        "createShell" => action(
            ActionRequest::StartShell {
                project: opt_field(cmd, "project"),
                cwd: opt_field(cmd, "cwd"),
                cols,
                rows,
            },
            "startShell",
        ),
        "deleteChat" => {
            // Archive by session, never by tab; shells close
            // instead of archiving (same rule as the
            // delegate path in lib::remote_message).
            if cmd["kind"].as_str() == Some("shell") {
                action(ActionRequest::Close { session }, "archive")
            } else {
                action(
                    ActionRequest::Archive {
                        target_kind: "session".into(),
                        target_id: session,
                        with_missions: None,
                    },
                    "archive",
                )
            }
        }
        "resumeSession" => action(
            ActionRequest::Resume {
                session,
                cols,
                rows,
            },
            "resume",
        ),
        "forkSession" => action(
            ActionRequest::Fork {
                session,
                title: opt_field(cmd, "title"),
                cols,
                rows,
            },
            "fork",
        ),
        "restartSession" => action(
            ActionRequest::Restart {
                session,
                cols,
                rows,
            },
            "restart",
        ),
        "stopSession" => action(ActionRequest::Stop { session }, "stop"),
        "markViewed" => {
            action(ActionRequest::MarkViewed { session }, "")
        }
        "renameChat" | "renameSession" => {
            let target = if session.is_empty() {
                cmd["tab"].as_str().unwrap_or("").to_string()
            } else {
                session
            };
            let title = opt_field(cmd, "name")
                .or_else(|| opt_field(cmd, "title"))
                .unwrap_or_default();
            action(
                ActionRequest::Rename {
                    target_kind: "session".into(),
                    target_id: target,
                    name: title,
                },
                "rename",
            )
        }
        "unarchiveSession" => {
            return Err("远程节点协议不支持恢复归档会话".into())
        }
        "deleteArchivedSession" => {
            return Err("远程节点协议不支持删除已归档会话".into())
        }
        other => return Err(format!("未知命令：{other}")),
    })
}

// ---------------------------------------------------------------------
// ClientEvent -> rq event shapes
// ---------------------------------------------------------------------

/// Account/local fields the delegate `nodes` event carries
/// (local::delegate_nodes_event) that Qt's account page
/// and self-node pruning read.
pub struct NodesContext {
    pub local_enabled: bool,
    pub username: String,
    pub display_name: String,
    pub origin: String,
    pub host_name: String,
    /// Delegate `remoteState` vocabulary: connected /
    /// reconnecting / paused / off.
    pub remote_state: String,
}

impl NodesContext {
    fn from_store(identity: &Arc<Mutex<IdentityStore>>, stale: bool) -> Self {
        let local_enabled = crate::state::State::load().local_enabled;
        let enrollment = identity.lock().unwrap().enrollment();
        match enrollment {
            Some(enr) => NodesContext {
                local_enabled,
                username: enr.account.username.clone(),
                display_name: enr.account.display_name.clone(),
                origin: enr.origin.as_str(),
                host_name: enr.host_name.clone().unwrap_or_default(),
                remote_state: if enr.paused {
                    "paused".into()
                } else if !enr.has_credential {
                    "off".into()
                } else if stale {
                    "reconnecting".into()
                } else {
                    "connected".into()
                },
            },
            None => NodesContext {
                local_enabled,
                username: String::new(),
                display_name: String::new(),
                origin: Origin::default_hub().as_str(),
                host_name: String::new(),
                remote_state: "off".into(),
            },
        }
    }
}

/// Reshape one driver event into the rq event the GUI
/// consumes. `None` drops it (empty-tag results, e.g.
/// markViewed, which the delegate path also suppresses).
pub fn event_to_rq(event: &ClientEvent, nodes: &NodesContext) -> Option<Value> {
    match event {
        ClientEvent::Nodes { stale, .. } => {
            let mut ev = event.to_json();
            // Qt reads host["route"] (delegate rows carry
            // it); driver rows carry activeRoute.
            if let Some(hosts) = ev["hosts"].as_array_mut() {
                for host in hosts {
                    let route = host["activeRoute"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    host["route"] = json!(route);
                }
            }
            ev["localEnabled"] = json!(nodes.local_enabled);
            ev["username"] = json!(nodes.username);
            ev["displayName"] = json!(nodes.display_name);
            ev["origin"] = json!(nodes.origin);
            ev["hostName"] = json!(nodes.host_name);
            ev["remoteState"] = json!(nodes.remote_state);
            ev["remoteError"] = json!("");
            ev["stale"] = json!(stale);
            Some(ev)
        }
        ClientEvent::Result {
            host,
            tag,
            session,
            result,
        } => {
            if tag.is_empty() {
                return None;
            }
            if tag == "catalog" {
                // Same reshape as local.rs delegate catalog:
                // only name/available/enabled cross to Qt
                // (enabled absent = true, older hosts).
                let runtimes = result["runtimes"]
                    .as_array()
                    .or_else(|| result["result"]["runtimes"].as_array());
                let list: Vec<Value> = runtimes
                    .map(|list| {
                        list.iter()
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
                            .collect()
                    })
                    .unwrap_or_default();
                return Some(json!({
                    "event": "hostCatalog",
                    "host": host.as_str(),
                    "runtimes": list,
                }));
            }
            let mut ev = event.to_json();
            // Qt reads result.session for start/fork/resume/
            // restart; hosts that answer {id} (or omit the
            // session we already know) normalise here.
            if ev["result"].is_object()
                && ev["result"]["session"].as_str().is_none()
            {
                let known = ev["result"]["id"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| session.clone());
                if let Some(known) = known {
                    ev["result"]["session"] = json!(known);
                }
            }
            Some(ev)
        }
        _ => Some(event.to_json()),
    }
}

/// Action-result tags after which the delegate path
/// fetches a fresh overview; the companion host pushes
/// overview changes too, but one fetch keeps
/// create/archive snappy if the push lags.
fn result_wants_overview(tag: &str) -> bool {
    matches!(
        tag,
        "startChat"
            | "startShell"
            | "archive"
            | "resume"
            | "fork"
            | "restart"
            | "stop"
            | "rename"
    )
}

// ---------------------------------------------------------------------
// Running client handle + event sink
// ---------------------------------------------------------------------

struct RemoteSink {
    runtime: Weak<Runtime>,
    identity: Arc<Mutex<IdentityStore>>,
    handle: Mutex<Option<Weak<OwnRemoteClient>>>,
}

impl CompanionEventSink for RemoteSink {
    fn on_event(&self, event: ClientEvent) {
        let stale = matches!(event, ClientEvent::Nodes { stale: true, .. });
        // NodesContext reads persisted state + enrollment;
        // only pay for it on directory events.
        let nodes = if matches!(event, ClientEvent::Nodes { .. }) {
            NodesContext::from_store(&self.identity, stale)
        } else {
            NodesContext {
                local_enabled: true,
                username: String::new(),
                display_name: String::new(),
                origin: String::new(),
                host_name: String::new(),
                remote_state: String::new(),
            }
        };
        if let ClientEvent::Result { host, tag, .. } = &event {
            if result_wants_overview(tag) {
                if let Some(handle) =
                    self.handle.lock().unwrap().as_ref().and_then(Weak::upgrade)
                {
                    let _ = handle.send(ClientCommand::Overview {
                        host: host.clone(),
                    });
                }
            }
        }
        if let Some(rq) = event_to_rq(&event, &nodes) {
            if let Some(runtime) = self.runtime.upgrade() {
                runtime.broadcast_event(rq);
            }
        }
    }
}

/// Running companion client, installed into the runtime
/// as its [`RemoteBackend`]. The controller (own_host)
/// owns this handle; `stop` shuts the driver down and
/// joins its manager thread.
pub struct OwnRemoteClient {
    client: Mutex<Option<CompanionClient>>,
}

impl OwnRemoteClient {
    fn send(&self, command: ClientCommand) -> Result<(), String> {
        let guard = self.client.lock().unwrap();
        match guard.as_ref() {
            Some(client) => client
                .send_command(command)
                .map_err(|e| e.to_string()),
            None => Err("远程 companion client 已停止".into()),
        }
    }

    pub fn stop(&self) {
        let client = self.client.lock().unwrap().take();
        if let Some(client) = client {
            client.shutdown();
        }
    }
}

impl RemoteBackend for OwnRemoteClient {
    fn handle_command(&self, cmd: &Value) -> Result<(), String> {
        self.send(translate_command(cmd)?)
    }

    fn handle_input(&self, host: &str, session: &str, data: Vec<u8>) {
        let Ok(host) = Fingerprint::parse(host)
            .or_else(|_| Fingerprint::from_compact_hex(host))
        else {
            return;
        };
        let _ = self.send(ClientCommand::Input {
            host,
            session: session.to_string(),
            data,
        });
    }

    fn refresh_directory(&self, force: bool) {
        let _ = self.send(ClientCommand::RefreshDirectory { force });
    }
}

/// Start the companion client against the shared identity
/// store and install it into `runtime`. Origin and
/// self-fingerprint come from the enrollment / host
/// identity when present; without an enrollment the
/// client still runs (local directory rows + direct
/// pairing), directory fetches report no credential.
pub fn start_remote_client(
    runtime: &Arc<Runtime>,
    identity: Arc<Mutex<IdentityStore>>,
    dir: PathBuf,
) -> Result<Arc<OwnRemoteClient>, String> {
    let (origin, self_fingerprint) = {
        let store = identity.lock().unwrap();
        let origin = store
            .enrollment()
            .map(|enr| enr.origin)
            .unwrap_or_else(Origin::default_hub);
        let self_fingerprint =
            store.host_identity().map(|id| id.fingerprint);
        (origin, self_fingerprint)
    };
    let device_name =
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RunnerQt".into());
    let mut config = CompanionClientConfig {
        origin,
        self_fingerprint,
        ..CompanionClientConfig::default()
    };
    if crate::hub::valid_device_name(&device_name) {
        config.device_name = device_name;
    }
    let store: Arc<dyn ClientStore> =
        Arc::new(IdentityClientStore::new(identity.clone(), dir));
    let sink = Arc::new(RemoteSink {
        runtime: Arc::downgrade(runtime),
        identity,
        handle: Mutex::new(None),
    });
    let handle = Arc::new(OwnRemoteClient {
        client: Mutex::new(None),
    });
    *sink.handle.lock().unwrap() = Some(Arc::downgrade(&handle));
    let client = CompanionClient::spawn(config, store, sink)
        .map_err(|e| e.to_string())?;
    *handle.client.lock().unwrap() = Some(client);
    runtime.install_remote_client(Some(
        handle.clone() as Arc<dyn RemoteBackend>
    ));
    eprintln!("[runner-qt remote] companion client started");
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion_client::HostConnectionState;
    use crate::crypto::generate_static_keypair;

    fn fp() -> Fingerprint {
        Fingerprint::parse("300c 9c96 03b9 2a4b 39ed").unwrap()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-own-remote-test-{}-{tag}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn adapter(dir: &Path) -> IdentityClientStore {
        let identity = IdentityStore::open_in_dir(dir).unwrap();
        IdentityClientStore::new(Arc::new(Mutex::new(identity)), dir.to_path_buf())
    }

    #[test]
    fn sidecar_roundtrip_and_remove() {
        let dir = temp_dir("sidecar");
        let store = adapter(&dir);
        assert!(store.local_computers().unwrap().is_empty());
        let mut computer = LocalComputer::new(fp());
        computer.name = "srv".into();
        computer.lan = LearnedEndpoint {
            endpoint: Some(Endpoint::new("192.168.1.9", 41920).unwrap()),
            auto_learned: false,
        };
        computer.relay_host_id = Some(42);
        computer.route_override = Some(ComputerRoutePolicy {
            use_default: false,
            order: vec![RouteKind::Relay, RouteKind::Lan],
            disabled: [RouteKind::Tailscale].into_iter().collect(),
        });
        store.save_local_computer(&computer).unwrap();
        // Fresh adapter over the same dir reads it back.
        let reopened = adapter(&dir);
        assert_eq!(reopened.local_computers().unwrap(), vec![computer]);
        reopened.remove_local_computer(&fp()).unwrap();
        assert!(adapter(&dir).local_computers().unwrap().is_empty());
        // No temp files left behind by atomic writes.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_sidecar_is_preserved_and_blocks_writes() {
        let dir = temp_dir("corrupt");
        let path = dir.join(LOCAL_COMPUTERS_FILE);
        std::fs::write(&path, b"{not json").unwrap();
        let store = adapter(&dir);
        assert!(store.local_computers().is_err());
        assert!(store
            .save_local_computer(&LocalComputer::new(fp()))
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_keys_live_in_identity_store() {
        let dir = temp_dir("keys");
        let store = adapter(&dir);
        let origin = Origin::default_hub();
        assert!(store.credential(&origin).unwrap().is_none());
        assert!(store.client_key(&fp()).unwrap().is_none());
        // A key whose pinned host key does not hash to the
        // claimed fingerprint is refused.
        let host_keypair = generate_static_keypair().unwrap();
        let client_keypair = generate_static_keypair().unwrap();
        let mismatched = StoredClientKey {
            host_fingerprint: fp(),
            pinned_host_public_key: host_keypair.public,
            private_key: client_keypair.private.clone(),
            device_name: "RunnerQt".into(),
            paired_at: None,
        };
        assert!(store.store_client_key(&mismatched).is_err());
        let host_fp = crate::crypto::fingerprint_of(&host_keypair.public);
        let key = StoredClientKey {
            host_fingerprint: host_fp.clone(),
            ..mismatched
        };
        store.store_client_key(&key).unwrap();
        let loaded = store.client_key(&host_fp).unwrap().unwrap();
        assert_eq!(loaded.pinned_host_public_key, host_keypair.public);
        assert_eq!(&*loaded.private_key, &*client_keypair.private);
        assert_eq!(
            store.paired_fingerprints().unwrap(),
            [host_fp.clone()].into_iter().collect()
        );
        store.remove_client_key(&host_fp).unwrap();
        assert!(store.client_key(&host_fp).unwrap().is_none());
        assert!(store.paired_fingerprints().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn translate_rq_commands() {
        let host = fp().as_str().to_string();
        let cmd = |v: Value| translate_command(&v).unwrap();
        assert!(matches!(
            cmd(json!({"cmd":"connect","host":host})),
            ClientCommand::Connect { .. }
        ));
        assert!(matches!(
            cmd(json!({"cmd":"pair","host":host,"pin":"123456"})),
            ClientCommand::PairPin { .. }
        ));
        assert!(translate_command(
            &json!({"cmd":"pair","host":host,"pin":""})
        )
        .is_err());
        assert!(matches!(
            cmd(json!({"cmd":"unpair","host":host})),
            ClientCommand::ForgetHost { .. }
        ));
        match cmd(json!({"cmd":"openSession","host":host,
                         "session":"s1","cols":100,"rows":30,
                         "history":5000})) {
            ClientCommand::Attach { attach, .. } => {
                assert_eq!(attach.session, "s1");
                assert_eq!((attach.cols, attach.rows), (100, 30));
                assert_eq!(attach.history, Some(5000));
            }
            other => panic!("expected attach, got {other:?}"),
        }
        assert!(matches!(
            cmd(json!({"cmd":"takeControl","host":host,
                       "session":"s1","cols":90,"rows":28})),
            ClientCommand::Viewport { take_control: true, .. }
        ));
        assert!(matches!(
            cmd(json!({"cmd":"closeSession","host":host,"session":"s1"})),
            ClientCommand::Detach { .. }
        ));
        let action = |v: Value| match cmd(v) {
            ClientCommand::Action { action, tag, .. } => {
                (action.action_type().to_string(), tag.unwrap())
            }
            other => panic!("expected action, got {other:?}"),
        };
        assert_eq!(
            action(json!({"cmd":"fetchCatalog","host":host})),
            ("catalog".into(), "catalog".into())
        );
        assert_eq!(
            action(json!({"cmd":"createChat","host":host,
                          "project":"p1","cols":100,"rows":30})),
            ("startChat".into(), "startChat".into())
        );
        assert_eq!(
            action(json!({"cmd":"createShell","host":host})),
            ("startShell".into(), "startShell".into())
        );
        assert_eq!(
            action(json!({"cmd":"deleteChat","host":host,
                          "session":"s1","kind":"chat"})),
            ("archive".into(), "archive".into())
        );
        assert_eq!(
            action(json!({"cmd":"deleteChat","host":host,
                          "session":"s1","kind":"shell"})),
            ("close".into(), "archive".into())
        );
        for (rq, ty, tag) in [
            ("resumeSession", "resume", "resume"),
            ("forkSession", "fork", "fork"),
            ("restartSession", "restart", "restart"),
            ("stopSession", "stop", "stop"),
            ("markViewed", "markViewed", ""),
            ("renameChat", "rename", "rename"),
        ] {
            assert_eq!(
                action(json!({"cmd":rq,"host":host,"session":"s1",
                              "name":"new","cols":80,"rows":24})),
                (ty.into(), tag.into()),
                "{rq}"
            );
        }
        assert!(translate_command(
            &json!({"cmd":"unarchiveSession","host":host,"session":"s1"})
        )
        .is_err());
        assert!(translate_command(
            &json!({"cmd":"bogus","host":host})
        )
        .is_err());
        assert!(translate_command(
            &json!({"cmd":"connect","host":"not-a-fingerprint"})
        )
        .is_err());
        // Compact hex host ids are accepted too.
        assert!(matches!(
            cmd(json!({"cmd":"connect","host":fp().compact_hex()})),
            ClientCommand::Connect { .. }
        ));
    }

    fn nodes_ctx() -> NodesContext {
        NodesContext {
            local_enabled: false,
            username: "boss".into(),
            display_name: "Boss".into(),
            origin: "https://hub.example".into(),
            host_name: "HP".into(),
            remote_state: "connected".into(),
        }
    }

    #[test]
    fn nodes_event_enriched_with_account_fields() {
        let event = ClientEvent::Nodes {
            hosts: Vec::new(),
            hosts_json: vec![json!({
                "id": fp().as_str(), "name": "srv", "paired": true,
                "activeRoute": "relay",
            })],
            self_id: Some(fp()),
            stale: false,
        };
        let ev = event_to_rq(&event, &nodes_ctx()).unwrap();
        assert_eq!(ev["event"], "nodes");
        assert_eq!(ev["localEnabled"], false);
        assert_eq!(ev["username"], "boss");
        assert_eq!(ev["displayName"], "Boss");
        assert_eq!(ev["origin"], "https://hub.example");
        assert_eq!(ev["hostName"], "HP");
        assert_eq!(ev["remoteState"], "connected");
        assert_eq!(ev["remoteError"], "");
        assert_eq!(ev["selfId"], fp().as_str());
        assert_eq!(ev["hosts"][0]["route"], "relay");
    }

    #[test]
    fn catalog_result_reshaped_and_empty_tag_dropped() {
        let catalog = ClientEvent::Result {
            host: fp(),
            tag: "catalog".into(),
            session: None,
            result: json!({"runtimes": [
                {"name": "pi", "available": true},
                {"name": "codex", "available": false, "enabled": false},
                {"available": true},
            ]}),
        };
        let ev = event_to_rq(&catalog, &nodes_ctx()).unwrap();
        assert_eq!(ev["event"], "hostCatalog");
        assert_eq!(ev["host"], fp().as_str());
        assert_eq!(
            ev["runtimes"],
            json!([
                {"name": "pi", "available": true, "enabled": true},
                {"name": "codex", "available": false, "enabled": false},
            ])
        );
        let mark_viewed = ClientEvent::Result {
            host: fp(),
            tag: String::new(),
            session: Some("s1".into()),
            result: json!({}),
        };
        assert!(event_to_rq(&mark_viewed, &nodes_ctx()).is_none());
        // {id} results normalise to result.session.
        let started = ClientEvent::Result {
            host: fp(),
            tag: "startChat".into(),
            session: None,
            result: json!({"id": "s9"}),
        };
        let ev = event_to_rq(&started, &nodes_ctx()).unwrap();
        assert_eq!(ev["result"]["session"], "s9");
    }

    #[test]
    fn host_state_passes_through_to_json() {
        let event = ClientEvent::HostState {
            host: fp(),
            state: HostConnectionState::NeedsPairing,
            message: "needs pin".into(),
            route: None,
            latency_ms: None,
        };
        let ev = event_to_rq(&event, &nodes_ctx()).unwrap();
        assert_eq!(ev["event"], "hostState");
        assert_eq!(ev["state"], "needsPin");
        assert_eq!(ev["host"], fp().as_str());
    }

    #[test]
    fn credential_gated_until_activated() {
        // Boss HP 2027-01-02: enrolled (hub offline),
        // switched to own companion, directory RPC spent
        // the unactivated credential and hub answered
        // 401. The client store must refuse it with the
        // actionable NotActivated state until the first
        // relay welcome marks activation.
        let dir = temp_dir("not-activated");
        let identity = Arc::new(Mutex::new(
            IdentityStore::open_in_dir(&dir).unwrap(),
        ));
        let origin = Origin::default_hub();
        let credential = format!("rhc_{}", "a".repeat(43));
        {
            let mut store = identity.lock().unwrap();
            store.load_or_create_host_identity(1).unwrap();
            let approved = crate::hub::ApprovedEnrollment {
                host_id: "host-1".into(),
                relay_url: format!("{}/relay/host", origin.as_str())
                    .replace("https://", "wss://"),
                account: crate::hub::Account {
                    username: "hhh".into(),
                    display_name: "h".into(),
                },
                claim_expires_at: "2027-01-03T00:00:00Z".into(),
            };
            store
                .store_enrollment_paused(
                    &origin, &approved, &credential, false, true,
                )
                .unwrap();
        }
        let client =
            IdentityClientStore::new(identity.clone(), dir.clone());
        match client.credential(&origin) {
            Err(ClientError::NotActivated) => {}
            _ => panic!("expected NotActivated"),
        }
        identity
            .lock()
            .unwrap()
            .mark_enrollment_activated(Some("HP"))
            .unwrap();
        assert_eq!(
            client.credential(&origin).unwrap().unwrap().as_str(),
            credential.as_str()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
