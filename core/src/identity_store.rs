//! Persistent identity / trust store for the own daemon.
//!
//! This is the on-disk home for everything the own-daemon
//! backend must remember across restarts (02 §3.1, §6, §7):
//!
//! * the host identity key pair (X25519 static key; its public
//!   key fingerprint is this computer's stable ID) and the
//!   pairing PIN that lives with it;
//! * the hub enrollment credential (`rhc_…`) plus the
//!   enrollment metadata it belongs to (origin, host id, relay
//!   URL, account, activation/pause state);
//! * the host-side trust table: paired client devices
//!   (fingerprint + pinned client public key + name/kind),
//!   the PIN failure guard, and revocation tombstones;
//! * client-side per-host keys: one X25519 key pair per paired
//!   host, with that host's public key pinned, plus revocation
//!   tombstones for unpaired hosts.
//!
//! It reuses the existing protocol types instead of inventing
//! parallel ones: [`Fingerprint`], [`PublicKey32`],
//! [`Origin`], [`Account`], [`ApprovedEnrollment`],
//! [`CredentialRef`], [`SecretKeyHandle`], [`ClientKeyRef`]
//! and [`HostIdentity`] from [`crate::hub`], and key
//! generation / derivation / fingerprinting from
//! [`crate::crypto`]. [`IdentityStore`] also implements
//! [`SecretStore`] so hub-facing code can stay behind that
//! trait; the inherent methods are the richer surface (the
//! trait's `store_credential` carries no enrollment metadata,
//! so prefer [`IdentityStore::store_enrollment`]).
//!
//! Wiring note: this module is not declared in `lib.rs` yet;
//! declaring it (and deciding which process owns the file) is
//! the integration step. Nothing here runs until then.
//!
//! # File format (version 1)
//!
//! One JSON file (default name [`STORE_FILE_NAME`]) plus a
//! same-generation backup sibling (`<name>.bak`):
//!
//! ```json
//! {
//!   "format": "runner-qt-identity-store",
//!   "version": 1,
//!   "generation": 7,
//!   "checksum": "<sha256 hex of the payload object>",
//!   "payload": {
//!     "host_identity": {
//!       "private_key_b64": "<redacted>", "public_key_b64": "…",
//!       "fingerprint": "300c 9c96 …", "pin": "<redacted>",
//!       "created_at_secs": 0
//!     },
//!     "credential": { "origin": "https://…", "value": "<redacted>" },
//!     "enrollment": { "origin": "…", "host_id": "…", "relay_url": "wss://…",
//!                     "account": {"username": "…", "display_name": "…"},
//!                     "host_name": null, "fingerprint": "…",
//!                     "activated": true, "claim_expires_at": "…",
//!                     "paused": false },
//!     "pin_guard": { "failed_pins": 0, "pin_locked": false },
//!     "paired_devices": [ { "fingerprint": "…", "name": "…",
//!                           "public_key_b64": "…", "paired_at_secs": 0,
//!                           "last_seen_at_secs": null, "kind": "phone" } ],
//!     "client_keys": [ { "host_fingerprint": "…",
//!                        "pinned_host_public_key_b64": "…",
//!                        "private_key_b64": "<redacted>",
//!                        "public_key_b64": "…", "name": null,
//!                        "paired_at_secs": 0 } ],
//!     "revoked_paired_devices": [ { "fingerprint": "…",
//!                                   "revoked_at_secs": 0 } ],
//!     "revoked_client_keys": []
//!   }
//! }
//! ```
//!
//! `generation` increases by one on every persisted mutation.
//! `checksum` is SHA-256 over the canonical serialization of
//! `payload`; it detects corruption and accidental edits. It
//! is *not* authenticity: anyone who can write the file can
//! recompute it, which is why the permissions below matter.
//! Unknown fields are rejected (`deny_unknown_fields`) so a
//! future format change must bump `version` instead of being
//! silently half-read by this code. On load, every record is
//! also validated semantically: stored public keys and
//! fingerprints must match the stored private keys, the
//! credential must match the `rhc_…` format, the PIN must be
//! 6 digits, fingerprints must be unique, a fingerprint may
//! not be both trusted and revoked, and so on. Any failure
//! makes the file "corrupt" for recovery purposes.
//!
//! # Atomic write and corruption recovery
//!
//! Every mutation is applied to a clone, validated, then
//! persisted, and only then swapped into memory; a failed
//! persist leaves the in-memory state untouched. Persisting
//! writes the backup first and the main file second, each by
//! writing a temp file in the same directory, fsyncing it,
//! and renaming over the target (directory fsync is attempted
//! on Unix). A crash therefore leaves either the old pair or
//! a backup one generation ahead of the main file, never a
//! torn file.
//!
//! [`IdentityStore::open`] recovers as follows:
//!
//! * main valid, backup not newer: use main;
//! * backup valid and newer (crash mid-save), or main missing
//!   with a valid backup: use the backup and rewrite main;
//! * main corrupt, backup valid: quarantine main byte-for-byte
//!   as `<name>.bad-<pid>-<n>`, restore from the backup, and
//!   say so in [`RecoveryReport`];
//! * main corrupt/missing and no valid backup: **error, files
//!   preserved untouched**. In particular a corrupt host
//!   identity is never silently regenerated — a new key means
//!   a new fingerprint and every pairing breaks (02 §3.2). The
//!   explicit escape hatch is
//!   [`IdentityStore::quarantine_corrupt_files`] with user
//!   confirmation, after which a fresh store can be created.
//! * unknown `format`, unsupported `version`, a symlink in
//!   place of the file, or (Unix) group/other-accessible
//!   permissions are hard errors, preserved as-is: falling
//!   back to an older backup in those cases could silently
//!   downgrade state written by a newer build.
//!
//! Recovery restores the backup's generation. Because the
//! backup is written first at the same generation, that is
//! normally the latest state; if an older backup is ever
//! restored (e.g. hand-copied), revocations made after that
//! generation are not in it, so callers must surface
//! [`RecoveryReport::source`] to the user instead of
//! recovering silently.
//!
//! # Permissions — read this before choosing a path
//!
//! Secrets in this file are base64 *plaintext*. This module
//! provides no encryption at rest; protection is filesystem
//! permissions only. On Unix the store file and backup are
//! created `0600`, a directory this module creates is `0700`,
//! loading refuses a store file that group/other can access
//! and a parent directory other can write, and symlinks
//! are refused. On Windows there is no mode to set: the file
//! inherits the directory ACL, so the caller must place it in
//! a per-user directory only that user can read (e.g. under
//! `%APPDATA%\RunnerQt`), never in the repo, a synced folder,
//! or a shared directory. Moving secrets into the OS store
//! (Windows Credential Manager / Keychain, 02 §7) remains the
//! hardening step; the versioned format is the migration seam.
//!
//! # Concurrency
//!
//! One process must own the store (the own daemon). There is
//! no inter-process locking: two writers would race on
//! generation and last-writer-wins. All timestamps are
//! injected `now_secs` (hub-module style); this module reads
//! no clock except for temp/quarantine file uniqueness.
//!
//! Secret handling: private keys, the credential and the PIN
//! are held in `Zeroizing` storage, every `Debug` impl that
//! could reach them is redacted, and error messages never
//! include secret values or file contents.

use crate::crypto::{
    fingerprint_of, generate_static_keypair, public_from_private, StaticKeypair,
};
use crate::hub::{
    b64_decode, b64_encode, is_weak_pin, valid_credential_format,
    valid_device_name, valid_pin, Account, ApprovedEnrollment, ClientKeyRef,
    ClientKind, CredentialRef, Fingerprint, HostIdentity, HubError, HubResult,
    Origin, PairHostGuard, PublicKey32, RejectReason, SecretKeyHandle,
    SecretStore, PIN_MAX_FAILURES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, Zeroizing};

/// Default file name inside the store directory
/// ([`IdentityStore::open_in_dir`]).
pub const STORE_FILE_NAME: &str = "identity-store.json";
/// Envelope `format` tag; anything else is not our file.
pub const STORE_FORMAT: &str = "runner-qt-identity-store";
/// The only envelope version this build reads or writes.
pub const STORE_FORMAT_VERSION: u64 = 1;
/// Refuse to read a store file larger than this (corruption /
/// wrong-file guard; a real store is a few KiB).
pub const MAX_STORE_BYTES: u64 = 1024 * 1024;
/// Trust-table size cap (also enforced on load).
pub const MAX_PAIRED_DEVICES: usize = 512;
/// Per-host client-key cap (also enforced on load).
pub const MAX_CLIENT_KEYS: usize = 512;

// ---------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------

#[derive(Debug)]
pub enum IdentityStoreError {
    /// Filesystem failure. `op` names the step; the OS error
    /// may contain a path but never file contents.
    Io { op: &'static str, source: std::io::Error },
    /// The file (and its backup, if any) could not be used.
    /// Originals are preserved; see the module docs for the
    /// explicit quarantine-and-reset path.
    Corrupt { reason: &'static str },
    /// Envelope `format` is not [`STORE_FORMAT`].
    UnsupportedFormat { path: PathBuf },
    /// Envelope version this build does not read.
    UnsupportedVersion { found: u64 },
    /// Unix mode grants group/other access (file) or other
    /// write access (parent directory). Refused, not
    /// chmodded: the user should see and fix this.
    InsecurePermissions { path: PathBuf, mode: u32 },
    /// A symlink stands where the store file/backup/dir
    /// should be; refused so secrets never follow a link.
    SymlinkRefused { path: PathBuf },
    /// A host identity already exists and the supplied key
    /// differs. Identity is never overwritten implicitly;
    /// see `reset_host_identity`.
    AlreadyProvisioned,
    /// The operation needs a host identity first
    /// (`load_or_create_host_identity`).
    HostIdentityMissing,
    /// PIN is not exactly 6 ASCII digits.
    InvalidPin,
    /// Credential does not match the `rhc_…` format.
    InvalidCredential,
    /// Device/host name failed validation.
    InvalidDeviceName,
    /// An enrollment/credential for a different origin is
    /// already stored; delete it (logout) before enrolling
    /// elsewhere so nothing is silently replaced.
    OriginMismatch,
    /// A destructive operation was called without
    /// `confirmed: true`.
    ConfirmationRequired,
    /// Key generation failed in the crypto layer.
    Crypto(&'static str),
    /// Caller-supplied data failed validation; the string is
    /// a static reason, never the offending value.
    Validation(&'static str),
}

impl fmt::Display for IdentityStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityStoreError::Io { op, source } => {
                write!(f, "identity store {op} failed: {source}")
            }
            IdentityStoreError::Corrupt { reason } => write!(
                f,
                "identity store is corrupt ({reason}); original files \
                 preserved, not overwritten"
            ),
            IdentityStoreError::UnsupportedFormat { path } => write!(
                f,
                "{} is not a {STORE_FORMAT} file; left untouched",
                path.display()
            ),
            IdentityStoreError::UnsupportedVersion { found } => write!(
                f,
                "identity store version {found} is not supported by this \
                 build (reads {STORE_FORMAT_VERSION}); left untouched"
            ),
            IdentityStoreError::InsecurePermissions { path, mode } => write!(
                f,
                "{} has mode {mode:04o}, too permissive for the \
                 identity store",
                path.display()
            ),
            IdentityStoreError::SymlinkRefused { path } => write!(
                f,
                "{} is a symlink; refusing to use it for the identity store",
                path.display()
            ),
            IdentityStoreError::AlreadyProvisioned => write!(
                f,
                "a different host identity is already provisioned; \
                 refusing to overwrite it"
            ),
            IdentityStoreError::HostIdentityMissing => {
                write!(f, "no host identity provisioned yet")
            }
            IdentityStoreError::InvalidPin => {
                write!(f, "PIN must be exactly 6 digits")
            }
            IdentityStoreError::InvalidCredential => {
                write!(f, "enrollment credential fails the rhc_ format check")
            }
            IdentityStoreError::InvalidDeviceName => {
                write!(f, "device name is empty, too long, or has control characters")
            }
            IdentityStoreError::OriginMismatch => write!(
                f,
                "an enrollment for a different origin is already stored; \
                 log out first"
            ),
            IdentityStoreError::ConfirmationRequired => write!(
                f,
                "this operation destroys identity/trust state and requires \
                 explicit confirmation"
            ),
            IdentityStoreError::Crypto(what) => {
                write!(f, "crypto operation failed: {what}")
            }
            IdentityStoreError::Validation(reason) => {
                write!(f, "invalid identity store data: {reason}")
            }
        }
    }
}
impl std::error::Error for IdentityStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IdentityStoreError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub type IdentityStoreResult<T> = Result<T, IdentityStoreError>;

fn io_err(op: &'static str) -> impl Fn(std::io::Error) -> IdentityStoreError {
    move |source| IdentityStoreError::Io { op, source }
}

// ---------------------------------------------------------------------
// Public views (no secret material)
// ---------------------------------------------------------------------

/// Where the state returned by [`IdentityStore::open`] came
/// from. Anything but `Main`/`Fresh` should be surfaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySource {
    /// No file existed; empty store, nothing written yet.
    Fresh,
    /// The main file, as expected.
    Main,
    /// The backup: main was missing, corrupt (quarantined),
    /// or a generation behind (crash mid-save).
    Backup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub source: RecoverySource,
    /// Corrupt main file preserved under this name, if any.
    pub quarantined_path: Option<PathBuf>,
    /// A backup existed but was itself corrupt while main was
    /// usable; the next save rewrites it.
    pub backup_corrupt: bool,
    /// Restoring main from the backup failed (state was still
    /// loaded from the backup; the next save retries).
    pub restore_error: Option<String>,
}

impl RecoveryReport {
    fn plain(source: RecoverySource) -> RecoveryReport {
        RecoveryReport {
            source,
            quarantined_path: None,
            backup_corrupt: false,
            restore_error: None,
        }
    }
}

/// Host identity as shown to UI/protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentityView {
    pub public_key: PublicKey32,
    pub fingerprint: Fingerprint,
    pub created_at_secs: u64,
    pub has_pin: bool,
}

/// Enrollment metadata (never the credential itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentView {
    pub origin: Origin,
    pub host_id: String,
    pub relay_url: String,
    pub account: Account,
    pub host_name: Option<String>,
    pub fingerprint: Fingerprint,
    pub activated: bool,
    pub claim_expires_at: String,
    pub paused: bool,
    pub has_credential: bool,
}

/// One trusted client device (host-side trust table row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDevice {
    /// Fingerprint of `public_key`; the trust-table key.
    pub fingerprint: Fingerprint,
    pub name: String,
    pub public_key: PublicKey32,
    pub paired_at_secs: u64,
    pub last_seen_at_secs: Option<u64>,
    pub kind: ClientKind,
}

/// One per-host client key, public side only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientKeyView {
    pub host_fingerprint: Fingerprint,
    pub pinned_host_public_key: PublicKey32,
    pub public_key: PublicKey32,
    pub name: Option<String>,
    pub paired_at_secs: u64,
}

/// A revocation tombstone. Kept so "revoked" is distinguishable
/// from "never paired", and so recovery to an older generation
/// is visible. A fresh explicit pairing clears the tombstone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revocation {
    pub fingerprint: Fingerprint,
    pub revoked_at_secs: u64,
}

// ---------------------------------------------------------------------
// Internal records (secret-bearing; Debug redacted)
// ---------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct HostIdentityRecord {
    private_key: Zeroizing<[u8; 32]>,
    public_key: PublicKey32,
    fingerprint: Fingerprint,
    pin: Option<Zeroizing<String>>,
    created_at_secs: u64,
}
impl fmt::Debug for HostIdentityRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostIdentityRecord")
            .field("private_key", &"<redacted>")
            .field("fingerprint", &self.fingerprint)
            .field("pin", &self.pin.as_ref().map(|_| "<redacted>"))
            .field("created_at_secs", &self.created_at_secs)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StoredCredential {
    origin: Origin,
    value: Zeroizing<String>,
}
impl fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredential")
            .field("origin", &self.origin.as_str())
            .field("value", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnrollmentRecord {
    origin: Origin,
    host_id: String,
    relay_url: String,
    account: Account,
    host_name: Option<String>,
    fingerprint: Fingerprint,
    activated: bool,
    claim_expires_at: String,
    paused: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ClientKeyRecord {
    host_fingerprint: Fingerprint,
    pinned_host_public_key: PublicKey32,
    private_key: Zeroizing<[u8; 32]>,
    public_key: PublicKey32,
    name: Option<String>,
    paired_at_secs: u64,
}
impl fmt::Debug for ClientKeyRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientKeyRecord")
            .field("host_fingerprint", &self.host_fingerprint)
            .field("private_key", &"<redacted>")
            .field("name", &self.name)
            .field("paired_at_secs", &self.paired_at_secs)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
struct StoreData {
    host_identity: Option<HostIdentityRecord>,
    credential: Option<StoredCredential>,
    enrollment: Option<EnrollmentRecord>,
    failed_pins: u32,
    pin_locked: bool,
    paired_devices: Vec<PairedDevice>,
    client_keys: Vec<ClientKeyRecord>,
    revoked_paired_devices: Vec<Revocation>,
    revoked_client_keys: Vec<Revocation>,
}
impl fmt::Debug for StoreData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreData")
            .field("host_identity", &self.host_identity)
            .field("credential", &self.credential)
            .field("enrollment", &self.enrollment)
            .field("failed_pins", &self.failed_pins)
            .field("pin_locked", &self.pin_locked)
            .field("paired_devices", &self.paired_devices.len())
            .field("client_keys", &self.client_keys)
            .field("revoked_paired_devices", &self.revoked_paired_devices.len())
            .field("revoked_client_keys", &self.revoked_client_keys.len())
            .finish()
    }
}

// ---------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------

pub struct IdentityStore {
    path: PathBuf,
    generation: u64,
    data: StoreData,
    recovery: RecoveryReport,
}

impl fmt::Debug for IdentityStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityStore")
            .field("path", &self.path)
            .field("generation", &self.generation)
            .field("data", &self.data)
            .field("recovery", &self.recovery)
            .finish()
    }
}

impl IdentityStore {
    /// Open (or, if absent, start) the store at `path`,
    /// recovering from the `<path>.bak` backup when the main
    /// file is missing/corrupt/behind. See the module docs
    /// for the exact rules; a missing file writes nothing
    /// until the first mutation.
    pub fn open(path: impl Into<PathBuf>) -> IdentityStoreResult<IdentityStore> {
        let path = path.into();
        if path.file_name().is_none() {
            return Err(IdentityStoreError::Validation(
                "store path has no file name",
            ));
        }
        check_parent_dir(&path)?;
        let main = read_candidate(&path)?;
        let backup = read_candidate(&backup_path(&path))?;
        match (main, backup) {
            (Candidate::Valid { data, generation },
             Candidate::Valid { data: bak_data, generation: bak_generation })
                if bak_generation > generation =>
            {
                // Crash between backup and main rename: the
                // backup is the completed save.
                Ok(Self::restored(path, bak_data, bak_generation, None, true))
            }
            (Candidate::Valid { data, generation }, backup) => {
                let mut report = RecoveryReport::plain(RecoverySource::Main);
                report.backup_corrupt =
                    matches!(backup, Candidate::Corrupt { .. });
                Ok(IdentityStore { path, generation, data, recovery: report })
            }
            (Candidate::Missing, Candidate::Valid { data, generation }) => {
                Ok(Self::restored(path, data, generation, None, true))
            }
            (Candidate::Missing, Candidate::Missing) => Ok(IdentityStore {
                path,
                generation: 0,
                data: StoreData::default(),
                recovery: RecoveryReport::plain(RecoverySource::Fresh),
            }),
            (Candidate::Missing, Candidate::Corrupt { reason }) => {
                Err(IdentityStoreError::Corrupt { reason })
            }
            (Candidate::Corrupt { .. },
             Candidate::Valid { data, generation }) => {
                // Preserve the corrupt main byte-for-byte
                // before restoring over it. If quarantining
                // fails we still load the backup but do not
                // overwrite main until the next mutation.
                let (quarantined, quarantine_error) = match quarantine_file(&path) {
                    Ok(q) => (Some(q), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                // Only rewrite main once the corrupt bytes are
                // safely quarantined; otherwise leave main
                // untouched for manual recovery.
                let rewrite_main = quarantine_error.is_none();
                let mut store = Self::restored(
                    path,
                    data,
                    generation,
                    quarantined,
                    rewrite_main,
                );
                if quarantine_error.is_some() {
                    store.recovery.restore_error = quarantine_error;
                }
                Ok(store)
            }
            (Candidate::Corrupt { reason }, _) => {
                Err(IdentityStoreError::Corrupt { reason })
            }
        }
    }

    /// Open `dir`/[`STORE_FILE_NAME`]. The directory is
    /// created (0700 on Unix) on first save, not on open.
    pub fn open_in_dir(dir: impl AsRef<Path>) -> IdentityStoreResult<IdentityStore> {
        Self::open(dir.as_ref().join(STORE_FILE_NAME))
    }

    fn restored(
        path: PathBuf,
        data: StoreData,
        generation: u64,
        quarantined_path: Option<PathBuf>,
        rewrite_main: bool,
    ) -> IdentityStore {
        let mut report = RecoveryReport::plain(RecoverySource::Backup);
        report.quarantined_path = quarantined_path;
        // Best effort: rewrite main (and backup) at the same
        // generation so the next open is a plain Main load.
        if rewrite_main {
            if let Err(e) = persist(&path, &data, generation) {
                report.restore_error = Some(e.to_string());
            }
        }
        IdentityStore { path, generation, data, recovery: report }
    }

    /// Explicit corruption escape hatch, for when
    /// [`IdentityStore::open`] refuses: move main and backup
    /// aside as `<name>.bad-<pid>-<n>` (bytes preserved for
    /// manual recovery) so a fresh store can be created.
    /// Destroys the live identity/trust state, hence
    /// `confirmed` must be true — the caller owns getting
    /// that confirmation from the user. Returns the paths
    /// moved (empty if neither file existed).
    pub fn quarantine_corrupt_files(
        path: &Path,
        confirmed: bool,
    ) -> IdentityStoreResult<Vec<PathBuf>> {
        if !confirmed {
            return Err(IdentityStoreError::ConfirmationRequired);
        }
        let mut moved = Vec::new();
        for candidate in [path.to_path_buf(), backup_path(path)] {
            match std::fs::symlink_metadata(&candidate) {
                Ok(_) => moved.push(quarantine_file(&candidate)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("stat store file")(e)),
            }
        }
        Ok(moved)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Persisted mutation count; 0 means nothing saved yet.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.recovery
    }

    // -- host identity -------------------------------------------

    pub fn host_identity(&self) -> Option<HostIdentityView> {
        self.data.host_identity.as_ref().map(|id| HostIdentityView {
            public_key: id.public_key,
            fingerprint: id.fingerprint.clone(),
            created_at_secs: id.created_at_secs,
            has_pin: id.pin.is_some(),
        })
    }

    /// Hub-shaped identity: public key + fingerprint + a
    /// handle naming this store's entry (never the key).
    pub fn host_identity_ref(&self) -> HostIdentity {
        match &self.data.host_identity {
            Some(id) => HostIdentity::Provisioned {
                public_key: id.public_key,
                fingerprint: id.fingerprint.clone(),
                private_key: SecretKeyHandle::new("host-identity"),
            },
            None => HostIdentity::Unprovisioned,
        }
    }

    /// The host private key, for the Noise handshake. The
    /// caller owns the returned zeroizing copy.
    pub fn host_private_key(&self) -> Option<Zeroizing<[u8; 32]>> {
        self.data.host_identity.as_ref().map(|id| id.private_key.clone())
    }

    /// Load the host identity, generating and persisting one
    /// only if none exists (02 §3.2 step 1). An existing
    /// identity is returned unchanged; a corrupt store never
    /// reaches here because `open` refuses first.
    pub fn load_or_create_host_identity(
        &mut self,
        now_secs: u64,
    ) -> IdentityStoreResult<HostIdentityView> {
        if let Some(view) = self.host_identity() {
            return Ok(view);
        }
        let keypair = generate_static_keypair().map_err(crypto_err)?;
        self.provision_host_identity(&keypair, now_secs)
    }

    /// Provision a caller-generated host identity. Repeating
    /// the same key is a no-op; a different key is refused
    /// ([`IdentityStoreError::AlreadyProvisioned`]) so an
    /// identity can never be silently replaced.
    pub fn provision_host_identity(
        &mut self,
        keypair: &StaticKeypair,
        now_secs: u64,
    ) -> IdentityStoreResult<HostIdentityView> {
        if let Some(id) = &self.data.host_identity {
            if id.public_key == keypair.public
                && *id.private_key == *keypair.private
            {
                return Ok(self.host_identity().expect("identity present"));
            }
            return Err(IdentityStoreError::AlreadyProvisioned);
        }
        let record = HostIdentityRecord {
            private_key: keypair.private.clone(),
            public_key: keypair.public,
            fingerprint: fingerprint_of(&keypair.public),
            pin: None,
            created_at_secs: now_secs,
        };
        self.mutate(|data| {
            data.host_identity = Some(record);
            Ok(())
        })?;
        Ok(self.host_identity().expect("identity just provisioned"))
    }

    /// ResetIdentity (02 §3.2): new host identity, PIN and
    /// PIN guard cleared, enrollment + credential deleted,
    /// every paired device revoked (tombstoned). Per-host
    /// client keys are kept — they authenticate this machine
    /// to *other* hosts and are unaffected by this host's
    /// identity. Requires explicit confirmation; the old
    /// fingerprint and all pairings with it are gone.
    pub fn reset_host_identity(
        &mut self,
        confirmed: bool,
        now_secs: u64,
    ) -> IdentityStoreResult<HostIdentityView> {
        if !confirmed {
            return Err(IdentityStoreError::ConfirmationRequired);
        }
        let keypair = generate_static_keypair().map_err(crypto_err)?;
        let record = HostIdentityRecord {
            private_key: keypair.private.clone(),
            public_key: keypair.public,
            fingerprint: fingerprint_of(&keypair.public),
            pin: None,
            created_at_secs: now_secs,
        };
        self.mutate(|data| {
            data.host_identity = Some(record);
            data.credential = None;
            data.enrollment = None;
            data.failed_pins = 0;
            data.pin_locked = false;
            for device in data.paired_devices.drain(..) {
                upsert_revocation(
                    &mut data.revoked_paired_devices,
                    device.fingerprint,
                    now_secs,
                );
            }
            Ok(())
        })?;
        Ok(self.host_identity().expect("identity just reset"))
    }

    // -- PIN ------------------------------------------------------

    pub fn has_pin(&self) -> bool {
        self.data
            .host_identity
            .as_ref()
            .map_or(false, |id| id.pin.is_some())
    }

    /// The PIN itself, for CPace (PRS = PIN as ASCII). Never
    /// log it; the returned copy zeroizes on drop.
    pub fn pin(&self) -> Option<Zeroizing<String>> {
        self.data
            .host_identity
            .as_ref()
            .and_then(|id| id.pin.clone())
    }

    /// Set/replace the pairing PIN. Returns true if the PIN
    /// is weak (warn, do not reject — 02 §6.2). Setting a PIN
    /// is a local-owner action, so it also resets the failure
    /// guard/lock.
    pub fn set_pin(&mut self, pin: &str) -> IdentityStoreResult<bool> {
        if !valid_pin(pin) {
            return Err(IdentityStoreError::InvalidPin);
        }
        if self.data.host_identity.is_none() {
            return Err(IdentityStoreError::HostIdentityMissing);
        }
        let weak = is_weak_pin(pin);
        let pin = Zeroizing::new(pin.to_string());
        self.mutate(|data| {
            let id = data
                .host_identity
                .as_mut()
                .ok_or(IdentityStoreError::HostIdentityMissing)?;
            id.pin = Some(pin);
            data.failed_pins = 0;
            data.pin_locked = false;
            Ok(())
        })?;
        Ok(weak)
    }

    /// Remove the PIN (PIN pairing then rejects `noPin`) and
    /// reset the guard. Returns whether a PIN was set.
    pub fn clear_pin(&mut self) -> IdentityStoreResult<bool> {
        let had_pin = self.has_pin();
        self.mutate(|data| {
            if let Some(id) = &mut data.host_identity {
                id.pin = None;
            }
            data.failed_pins = 0;
            data.pin_locked = false;
            Ok(())
        })?;
        Ok(had_pin)
    }

    /// Hub-shaped pairing guard snapshot. The pairing-window
    /// fields are always empty here: the window secret is
    /// memory-only and never persisted (02 §6.2).
    pub fn pin_guard(&self) -> PairHostGuard {
        PairHostGuard {
            failed_pins: self.data.failed_pins,
            pin_locked: self.data.pin_locked,
            window_expires_at: None,
            window_failures: 0,
        }
    }

    /// Record a failed PIN pairing attempt, persisting the
    /// counter before returning so a restart cannot reset it.
    /// Locks at [`PIN_MAX_FAILURES`] (02 §6.2); further
    /// failures while locked do not increment.
    pub fn record_pin_failure(&mut self) -> IdentityStoreResult<RejectReason> {
        if !self.has_pin() {
            return Ok(RejectReason::NoPin);
        }
        if self.data.pin_locked {
            return Ok(RejectReason::PinLocked);
        }
        self.mutate(|data| {
            data.failed_pins = data.failed_pins.saturating_add(1);
            if data.failed_pins >= PIN_MAX_FAILURES {
                data.failed_pins = PIN_MAX_FAILURES;
                data.pin_locked = true;
            }
            Ok(())
        })?;
        Ok(if self.data.pin_locked {
            RejectReason::PinLocked
        } else {
            RejectReason::WrongPin
        })
    }

    /// A successful PIN pairing clears the failure counter
    /// (link pairing must not call this — 02 §6.2).
    pub fn record_pin_success(&mut self) -> IdentityStoreResult<()> {
        self.mutate(|data| {
            data.failed_pins = 0;
            data.pin_locked = false;
            Ok(())
        })
    }

    /// Local unlock of a locked PIN (host-local action only).
    pub fn unlock_pin(&mut self) -> IdentityStoreResult<()> {
        self.record_pin_success()
    }

    // -- enrollment credential ------------------------------------

    pub fn enrollment(&self) -> Option<EnrollmentView> {
        self.data.enrollment.as_ref().map(|e| EnrollmentView {
            origin: e.origin.clone(),
            host_id: e.host_id.clone(),
            relay_url: e.relay_url.clone(),
            account: e.account.clone(),
            host_name: e.host_name.clone(),
            fingerprint: e.fingerprint.clone(),
            activated: e.activated,
            claim_expires_at: e.claim_expires_at.clone(),
            paused: e.paused,
            has_credential: self.data.credential.is_some(),
        })
    }

    /// Opaque credential reference for hub RPC construction,
    /// if a credential for exactly this origin is stored.
    pub fn credential_ref(&self, origin: &Origin) -> Option<CredentialRef> {
        match &self.data.credential {
            Some(c) if c.origin == *origin => {
                Some(CredentialRef::new(origin.as_str()))
            }
            _ => None,
        }
    }

    /// The credential value for the Bearer header, only for
    /// the origin it was issued by. Zeroizing copy; never log.
    pub fn credential_for_origin(
        &self,
        origin: &Origin,
    ) -> Option<Zeroizing<String>> {
        match &self.data.credential {
            Some(c) if c.origin == *origin => Some(c.value.clone()),
            _ => None,
        }
    }

    /// Persist an approved enrollment and its credential
    /// atomically (02 §3.2 step 4). Requires a provisioned
    /// host identity — the record is bound to its fingerprint.
    /// Re-enrolling at the same origin replaces the record;
    /// a different origin is refused until logout.
    pub fn store_enrollment(
        &mut self,
        origin: &Origin,
        approved: &ApprovedEnrollment,
        credential_value: &str,
        activated: bool,
    ) -> IdentityStoreResult<CredentialRef> {
        self.store_enrollment_paused(
            origin, approved, credential_value, activated, false)
    }

    /// [`Self::store_enrollment`] with the initial paused
    /// flag chosen by the caller. The enrollment driver
    /// persists `paused = true` while the account
    /// confirmation is outstanding (02 §3.2 step 5), so the
    /// relay host loop cannot come online before the user
    /// confirms the account; confirmation clears it via
    /// [`Self::set_enrollment_paused`]. One atomic write:
    /// there is no window where the record exists unpaused.
    pub fn store_enrollment_paused(
        &mut self,
        origin: &Origin,
        approved: &ApprovedEnrollment,
        credential_value: &str,
        activated: bool,
        paused: bool,
    ) -> IdentityStoreResult<CredentialRef> {
        if !valid_credential_format(credential_value) {
            return Err(IdentityStoreError::InvalidCredential);
        }
        origin
            .validate_relay_host_url(&approved.relay_url)
            .map_err(|_| {
                IdentityStoreError::Validation("relay URL fails origin check")
            })?;
        let identity = self
            .data
            .host_identity
            .as_ref()
            .ok_or(IdentityStoreError::HostIdentityMissing)?;
        let fingerprint = identity.fingerprint.clone();
        if let Some(existing) = &self.data.credential {
            if existing.origin != *origin {
                return Err(IdentityStoreError::OriginMismatch);
            }
        }
        if let Some(existing) = &self.data.enrollment {
            if existing.origin != *origin {
                return Err(IdentityStoreError::OriginMismatch);
            }
        }
        let record = EnrollmentRecord {
            origin: origin.clone(),
            host_id: approved.host_id.clone(),
            relay_url: approved.relay_url.clone(),
            account: Account {
                username: approved.account.username.clone(),
                // Hub-supplied display strings go through the
                // same redaction as logs before persisting.
                display_name: crate::hub::redact(&approved.account.display_name),
            },
            host_name: None,
            fingerprint,
            activated,
            claim_expires_at: approved.claim_expires_at.clone(),
            paused,
        };
        let credential = StoredCredential {
            origin: origin.clone(),
            value: Zeroizing::new(credential_value.to_string()),
        };
        self.mutate(|data| {
            data.credential = Some(credential);
            data.enrollment = Some(record);
            Ok(())
        })?;
        Ok(CredentialRef::new(origin.as_str()))
    }

    /// First relay welcome received (02 §3.2 step 6):
    /// mark activated and optionally record the hub-side
    /// host name (redacted before persisting).
    pub fn mark_enrollment_activated(
        &mut self,
        host_name: Option<&str>,
    ) -> IdentityStoreResult<()> {
        if self.data.enrollment.is_none() {
            return Err(IdentityStoreError::Validation("no enrollment stored"));
        }
        let host_name = host_name.map(crate::hub::redact);
        self.mutate(|data| {
            let e = data
                .enrollment
                .as_mut()
                .ok_or(IdentityStoreError::Validation("no enrollment stored"))?;
            e.activated = true;
            if host_name.is_some() {
                e.host_name = host_name;
            }
            Ok(())
        })
    }

    /// Pause/resume presence without logging out (02 §3.2).
    pub fn set_enrollment_paused(&mut self, paused: bool) -> IdentityStoreResult<()> {
        if self.data.enrollment.is_none() {
            return Err(IdentityStoreError::Validation("no enrollment stored"));
        }
        self.mutate(|data| {
            let e = data
                .enrollment
                .as_mut()
                .ok_or(IdentityStoreError::Validation("no enrollment stored"))?;
            e.paused = paused;
            Ok(())
        })
    }

    /// Logout, local half: delete credential + enrollment
    /// metadata. Identity, PIN, trust table and client keys
    /// are kept, so re-enrollment keeps the fingerprint
    /// (02 §3.2). Sending `SignOutHost` is the driver's job,
    /// before or after this. Returns whether anything was
    /// deleted.
    pub fn delete_enrollment(&mut self) -> IdentityStoreResult<bool> {
        let had = self.data.credential.is_some() || self.data.enrollment.is_some();
        self.mutate(|data| {
            data.credential = None;
            data.enrollment = None;
            Ok(())
        })?;
        Ok(had)
    }

    // -- paired devices / trust (host side) ------------------------

    pub fn paired_devices(&self) -> &[PairedDevice] {
        &self.data.paired_devices
    }

    pub fn paired_device(&self, fingerprint: &Fingerprint) -> Option<&PairedDevice> {
        self.data
            .paired_devices
            .iter()
            .find(|d| &d.fingerprint == fingerprint)
    }

    pub fn paired_device_by_public_key(
        &self,
        public_key: &PublicKey32,
    ) -> Option<&PairedDevice> {
        self.data
            .paired_devices
            .iter()
            .find(|d| &d.public_key == public_key)
    }

    /// IK authorization check (02 §6.3): is this client static
    /// key in the trust table? Pure lookup, no write; call
    /// [`IdentityStore::touch_paired_device`] separately if
    /// last-seen should be recorded.
    pub fn is_trusted_public_key(&self, public_key: &PublicKey32) -> bool {
        self.paired_device_by_public_key(public_key).is_some()
    }

    /// Persist trust for a client that completed pairing.
    /// The fingerprint is derived from the public key, never
    /// trusted from the caller. Re-pairing the same key
    /// updates name/kind/last-seen and clears any revocation
    /// tombstone. Call this *before* releasing the channel
    /// (trust is persisted before the device is let in,
    /// 02 §6.2); on error the device is not trusted.
    pub fn trust_paired_device(
        &mut self,
        public_key: PublicKey32,
        name: &str,
        kind: ClientKind,
        now_secs: u64,
    ) -> IdentityStoreResult<PairedDevice> {
        if !valid_device_name(name) {
            return Err(IdentityStoreError::InvalidDeviceName);
        }
        let fingerprint = fingerprint_of(&public_key);
        let name = name.to_string();
        self.mutate(|data| {
            data.revoked_paired_devices
                .retain(|r| r.fingerprint != fingerprint);
            if let Some(device) = data
                .paired_devices
                .iter_mut()
                .find(|d| d.fingerprint == fingerprint)
            {
                if device.public_key != public_key {
                    return Err(IdentityStoreError::Validation(
                        "fingerprint collision with a different public key",
                    ));
                }
                device.name = name;
                device.kind = kind;
                device.last_seen_at_secs = Some(
                    device.last_seen_at_secs.unwrap_or(now_secs).max(now_secs),
                );
                return Ok(device.clone());
            }
            if data.paired_devices.len() >= MAX_PAIRED_DEVICES {
                return Err(IdentityStoreError::Validation(
                    "paired device table is full",
                ));
            }
            let device = PairedDevice {
                fingerprint,
                name,
                public_key,
                paired_at_secs: now_secs,
                last_seen_at_secs: Some(now_secs),
                kind,
            };
            data.paired_devices.push(device.clone());
            Ok(device)
        })
    }

    /// Record last-seen (monotonic; older timestamps are a
    /// no-op and write nothing). Returns whether the device
    /// exists.
    pub fn touch_paired_device(
        &mut self,
        fingerprint: &Fingerprint,
        now_secs: u64,
    ) -> IdentityStoreResult<bool> {
        let fingerprint = fingerprint.clone();
        self.mutate(|data| {
            match data
                .paired_devices
                .iter_mut()
                .find(|d| d.fingerprint == fingerprint)
            {
                Some(device) => {
                    let seen = device.last_seen_at_secs.unwrap_or(0);
                    if now_secs > seen {
                        device.last_seen_at_secs = Some(now_secs);
                    }
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }

    /// Revoke a paired device: remove it from the trust table
    /// (its next IK connect rejects `unknownDevice`) and keep
    /// a tombstone. A tombstone is recorded even if no live
    /// entry existed. Returns whether a live entry was
    /// removed. Existing channels are the driver's to close.
    pub fn revoke_paired_device(
        &mut self,
        fingerprint: &Fingerprint,
        now_secs: u64,
    ) -> IdentityStoreResult<bool> {
        let fingerprint = fingerprint.clone();
        self.mutate(|data| {
            let before = data.paired_devices.len();
            data.paired_devices.retain(|d| d.fingerprint != fingerprint);
            upsert_revocation(
                &mut data.revoked_paired_devices,
                fingerprint,
                now_secs,
            );
            Ok(data.paired_devices.len() != before)
        })
    }

    /// Revoke every paired device; returns how many live
    /// entries were removed.
    pub fn revoke_all_paired_devices(
        &mut self,
        now_secs: u64,
    ) -> IdentityStoreResult<usize> {
        self.mutate(|data| {
            let count = data.paired_devices.len();
            for device in data.paired_devices.drain(..) {
                upsert_revocation(
                    &mut data.revoked_paired_devices,
                    device.fingerprint,
                    now_secs,
                );
            }
            Ok(count)
        })
    }

    pub fn revoked_paired_devices(&self) -> &[Revocation] {
        &self.data.revoked_paired_devices
    }

    pub fn is_paired_device_revoked(&self, fingerprint: &Fingerprint) -> bool {
        self.data
            .revoked_paired_devices
            .iter()
            .any(|r| &r.fingerprint == fingerprint)
    }

    // -- per-host client keys (client side) ------------------------

    pub fn client_keys(&self) -> Vec<ClientKeyView> {
        self.data.client_keys.iter().map(client_key_view).collect()
    }

    pub fn client_key(&self, host_fingerprint: &Fingerprint) -> Option<ClientKeyView> {
        self.data
            .client_keys
            .iter()
            .find(|k| &k.host_fingerprint == host_fingerprint)
            .map(client_key_view)
    }

    /// Hub-shaped reference (pinned host key + handle).
    pub fn client_key_ref(
        &self,
        host_fingerprint: &Fingerprint,
    ) -> Option<ClientKeyRef> {
        self.data
            .client_keys
            .iter()
            .find(|k| &k.host_fingerprint == host_fingerprint)
            .map(|k| ClientKeyRef {
                host_fingerprint: k.host_fingerprint.clone(),
                pinned_host_public_key: k.pinned_host_public_key,
                private_key: SecretKeyHandle::new(format!(
                    "client-keys/{}",
                    k.host_fingerprint.compact_hex()
                )),
            })
    }

    /// The client private key for one host, for Noise IK.
    pub fn client_private_key(
        &self,
        host_fingerprint: &Fingerprint,
    ) -> Option<Zeroizing<[u8; 32]>> {
        self.data
            .client_keys
            .iter()
            .find(|k| &k.host_fingerprint == host_fingerprint)
            .map(|k| k.private_key.clone())
    }

    /// Persist the client key pair generated for a pairing,
    /// pinning the host public key seen in the handshake.
    /// Call only after the first Data frame decrypts
    /// (02 §6.2) — before that, trust is unproven and nothing
    /// may be stored. The host fingerprint is derived from
    /// the pinned key. Re-pairing the same host replaces the
    /// key pair and clears any revocation tombstone.
    pub fn store_client_key(
        &mut self,
        keypair: &StaticKeypair,
        pinned_host_public_key: PublicKey32,
        name: Option<&str>,
        now_secs: u64,
    ) -> IdentityStoreResult<ClientKeyView> {
        if let Some(name) = name {
            if name.is_empty()
                || name.chars().count() > 256
                || name.chars().any(|c| c.is_control())
            {
                return Err(IdentityStoreError::InvalidDeviceName);
            }
        }
        let host_fingerprint = fingerprint_of(&pinned_host_public_key);
        let record = ClientKeyRecord {
            host_fingerprint: host_fingerprint.clone(),
            pinned_host_public_key,
            private_key: keypair.private.clone(),
            public_key: keypair.public,
            name: name.map(str::to_string),
            paired_at_secs: now_secs,
        };
        self.mutate(|data| {
            data.revoked_client_keys
                .retain(|r| r.fingerprint != host_fingerprint);
            if let Some(existing) = data
                .client_keys
                .iter_mut()
                .find(|k| k.host_fingerprint == host_fingerprint)
            {
                *existing = record;
                return Ok(client_key_view(existing));
            }
            if data.client_keys.len() >= MAX_CLIENT_KEYS {
                return Err(IdentityStoreError::Validation(
                    "client key table is full",
                ));
            }
            let view = client_key_view(&record);
            data.client_keys.push(record);
            Ok(view)
        })
    }

    /// Unpair from a host locally: delete its client key and
    /// keep a tombstone. Note this is only the local half —
    /// the host's trust table still holds the old client
    /// public key until revoked there. Returns whether a
    /// live key was removed.
    pub fn revoke_client_key(
        &mut self,
        host_fingerprint: &Fingerprint,
        now_secs: u64,
    ) -> IdentityStoreResult<bool> {
        let host_fingerprint = host_fingerprint.clone();
        self.mutate(|data| {
            let before = data.client_keys.len();
            data.client_keys
                .retain(|k| k.host_fingerprint != host_fingerprint);
            upsert_revocation(
                &mut data.revoked_client_keys,
                host_fingerprint,
                now_secs,
            );
            Ok(data.client_keys.len() != before)
        })
    }

    /// Delete every per-host client key; returns how many
    /// live keys were removed.
    pub fn revoke_all_client_keys(
        &mut self,
        now_secs: u64,
    ) -> IdentityStoreResult<usize> {
        self.mutate(|data| {
            let count = data.client_keys.len();
            for key in data.client_keys.drain(..) {
                upsert_revocation(
                    &mut data.revoked_client_keys,
                    key.host_fingerprint,
                    now_secs,
                );
            }
            Ok(count)
        })
    }

    pub fn revoked_client_keys(&self) -> &[Revocation] {
        &self.data.revoked_client_keys
    }

    pub fn is_client_key_revoked(&self, host_fingerprint: &Fingerprint) -> bool {
        self.data
            .revoked_client_keys
            .iter()
            .any(|r| &r.fingerprint == host_fingerprint)
    }

    // -- mutation plumbing ------------------------------------------

    /// Apply `f` to a clone, validate, persist at
    /// generation+1, then swap in. No change = no write.
    /// A persist failure leaves memory and generation as
    /// they were (the backup may be one generation ahead;
    /// `open` completes that save — see module docs).
    fn mutate<T>(
        &mut self,
        f: impl FnOnce(&mut StoreData) -> IdentityStoreResult<T>,
    ) -> IdentityStoreResult<T> {
        let mut next = self.data.clone();
        let out = f(&mut next)?;
        if next == self.data {
            return Ok(out);
        }
        validate_data(&next).map_err(IdentityStoreError::Validation)?;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(IdentityStoreError::Validation("generation overflow"))?;
        persist(&self.path, &next, generation)?;
        self.data = next;
        self.generation = generation;
        Ok(out)
    }
}

fn client_key_view(record: &ClientKeyRecord) -> ClientKeyView {
    ClientKeyView {
        host_fingerprint: record.host_fingerprint.clone(),
        pinned_host_public_key: record.pinned_host_public_key,
        public_key: record.public_key,
        name: record.name.clone(),
        paired_at_secs: record.paired_at_secs,
    }
}

fn upsert_revocation(
    list: &mut Vec<Revocation>,
    fingerprint: Fingerprint,
    now_secs: u64,
) {
    if let Some(existing) = list.iter_mut().find(|r| r.fingerprint == fingerprint) {
        existing.revoked_at_secs = existing.revoked_at_secs.max(now_secs);
    } else {
        list.push(Revocation { fingerprint, revoked_at_secs: now_secs });
    }
}

fn crypto_err(e: HubError) -> IdentityStoreError {
    match e {
        HubError::CryptoFailed(what) => IdentityStoreError::Crypto(what),
        _ => IdentityStoreError::Crypto("generate keypair"),
    }
}

// ---------------------------------------------------------------------
// hub::SecretStore boundary
// ---------------------------------------------------------------------

impl SecretStore for IdentityStore {
    fn load_credential(&self, origin: &Origin) -> HubResult<Option<CredentialRef>> {
        Ok(self.credential_ref(origin))
    }

    /// Credential-only store (no enrollment metadata). Prefer
    /// `store_enrollment`, which persists both atomically.
    fn store_credential(
        &mut self,
        origin: &Origin,
        credential_value: &str,
    ) -> HubResult<CredentialRef> {
        if !valid_credential_format(credential_value) {
            return Err(HubError::InvalidCredentialFormat);
        }
        if let Some(existing) = &self.data.credential {
            if existing.origin != *origin {
                return Err(HubError::InvalidMessage(
                    "credential for a different origin already stored".into(),
                ));
            }
        }
        if let Some(existing) = &self.data.enrollment {
            if existing.origin != *origin {
                return Err(HubError::InvalidMessage(
                    "enrollment for a different origin already stored".into(),
                ));
            }
        }
        let credential = StoredCredential {
            origin: origin.clone(),
            value: Zeroizing::new(credential_value.to_string()),
        };
        self.mutate(|data| {
            data.credential = Some(credential);
            Ok(())
        })
        .map_err(to_hub_error)?;
        Ok(CredentialRef::new(origin.as_str()))
    }

    /// Deletes credential *and* enrollment metadata (logout
    /// semantics): metadata without its credential is not a
    /// state this store keeps.
    fn delete_credential(&mut self, origin: &Origin) -> HubResult<()> {
        let matches = self
            .data
            .credential
            .as_ref()
            .map_or(false, |c| c.origin == *origin)
            || self
                .data
                .enrollment
                .as_ref()
                .map_or(false, |e| e.origin == *origin);
        if matches {
            self.delete_enrollment().map_err(to_hub_error)?;
        }
        Ok(())
    }

    fn load_host_identity(&self) -> HubResult<HostIdentity> {
        Ok(self.host_identity_ref())
    }

    fn load_client_key(&self, host: &Fingerprint) -> HubResult<Option<ClientKeyRef>> {
        Ok(self.client_key_ref(host))
    }
}

fn to_hub_error(e: IdentityStoreError) -> HubError {
    match e {
        IdentityStoreError::InvalidCredential => HubError::InvalidCredentialFormat,
        other => HubError::InvalidMessage(other.to_string()),
    }
}

// ---------------------------------------------------------------------
// Semantic validation (load + pre-persist)
// ---------------------------------------------------------------------

fn validate_data(data: &StoreData) -> Result<(), &'static str> {
    if data.paired_devices.len() > MAX_PAIRED_DEVICES {
        return Err("too many paired devices");
    }
    if data.client_keys.len() > MAX_CLIENT_KEYS {
        return Err("too many client keys");
    }
    if let Some(id) = &data.host_identity {
        if public_from_private(&id.private_key) != id.public_key {
            return Err("host public key does not match private key");
        }
        if fingerprint_of(&id.public_key) != id.fingerprint {
            return Err("host fingerprint does not match public key");
        }
        if let Some(pin) = &id.pin {
            if !valid_pin(pin) {
                return Err("stored PIN is not 6 digits");
            }
        }
    }
    // PIN guard invariants: capped counter, lock exactly at
    // the cap, and no guard state without a PIN.
    if data.failed_pins > PIN_MAX_FAILURES {
        return Err("failed PIN count above cap");
    }
    if data.pin_locked != (data.failed_pins >= PIN_MAX_FAILURES) {
        return Err("PIN lock state inconsistent with failure count");
    }
    let has_pin = data
        .host_identity
        .as_ref()
        .map_or(false, |id| id.pin.is_some());
    if !has_pin && (data.failed_pins != 0 || data.pin_locked) {
        return Err("PIN guard state without a PIN");
    }
    if let Some(credential) = &data.credential {
        if !valid_credential_format(&credential.value) {
            return Err("stored credential fails format check");
        }
    }
    if let Some(enrollment) = &data.enrollment {
        let identity = data
            .host_identity
            .as_ref()
            .ok_or("enrollment without host identity")?;
        if enrollment.fingerprint != identity.fingerprint {
            return Err("enrollment fingerprint differs from host identity");
        }
        match &data.credential {
            Some(c) if c.origin == enrollment.origin => {}
            _ => return Err("enrollment without matching credential"),
        }
        enrollment
            .origin
            .validate_relay_host_url(&enrollment.relay_url)
            .map_err(|_| "enrollment relay URL fails origin check")?;
        if enrollment.host_id.is_empty()
            || enrollment.host_id.chars().count() > 256
            || enrollment.host_id.chars().any(|c| c.is_control())
        {
            return Err("enrollment host id invalid");
        }
        if enrollment.account.username.is_empty()
            || enrollment.account.username.chars().count() > 256
            || enrollment.account.display_name.chars().count() > 256
        {
            return Err("enrollment account invalid");
        }
        if let Some(name) = &enrollment.host_name {
            if name.chars().count() > 256 || name.chars().any(|c| c.is_control()) {
                return Err("enrollment host name invalid");
            }
        }
        if enrollment.claim_expires_at.is_empty()
            || enrollment.claim_expires_at.chars().count() > 128
        {
            return Err("enrollment claim expiry invalid");
        }
    }
    let mut seen = BTreeSet::new();
    for device in &data.paired_devices {
        if !valid_device_name(&device.name) {
            return Err("paired device name invalid");
        }
        if fingerprint_of(&device.public_key) != device.fingerprint {
            return Err("paired device fingerprint does not match public key");
        }
        if !seen.insert(device.fingerprint.compact_hex()) {
            return Err("duplicate paired device fingerprint");
        }
        if let Some(seen_at) = device.last_seen_at_secs {
            if seen_at < device.paired_at_secs {
                return Err("paired device last-seen before paired-at");
            }
        }
    }
    validate_revocations(&data.revoked_paired_devices, &seen)?;
    let mut seen_hosts = BTreeSet::new();
    for key in &data.client_keys {
        if fingerprint_of(&key.pinned_host_public_key) != key.host_fingerprint {
            return Err("client key host fingerprint does not match pinned key");
        }
        if public_from_private(&key.private_key) != key.public_key {
            return Err("client public key does not match private key");
        }
        if !seen_hosts.insert(key.host_fingerprint.compact_hex()) {
            return Err("duplicate client key host fingerprint");
        }
        if let Some(name) = &key.name {
            if name.is_empty()
                || name.chars().count() > 256
                || name.chars().any(|c| c.is_control())
            {
                return Err("client key name invalid");
            }
        }
    }
    validate_revocations(&data.revoked_client_keys, &seen_hosts)?;
    Ok(())
}

fn validate_revocations(
    revocations: &[Revocation],
    live: &BTreeSet<String>,
) -> Result<(), &'static str> {
    let mut seen = BTreeSet::new();
    for revocation in revocations {
        let compact = revocation.fingerprint.compact_hex();
        if live.contains(&compact) {
            return Err("fingerprint is both live and revoked");
        }
        if !seen.insert(compact) {
            return Err("duplicate revocation fingerprint");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// File format DTOs
// ---------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvelopeDto {
    format: String,
    version: u64,
    generation: u64,
    checksum: String,
    payload: PayloadDto,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadDto {
    host_identity: Option<HostIdentityDto>,
    credential: Option<CredentialDto>,
    enrollment: Option<EnrollmentDto>,
    pin_guard: PinGuardDto,
    paired_devices: Vec<PairedDeviceDto>,
    client_keys: Vec<ClientKeyDto>,
    revoked_paired_devices: Vec<RevocationDto>,
    revoked_client_keys: Vec<RevocationDto>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostIdentityDto {
    private_key_b64: String,
    public_key_b64: String,
    fingerprint: String,
    pin: Option<String>,
    created_at_secs: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialDto {
    origin: String,
    value: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountDto {
    username: String,
    display_name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentDto {
    origin: String,
    host_id: String,
    relay_url: String,
    account: AccountDto,
    host_name: Option<String>,
    fingerprint: String,
    activated: bool,
    claim_expires_at: String,
    paused: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinGuardDto {
    failed_pins: u32,
    pin_locked: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairedDeviceDto {
    fingerprint: String,
    name: String,
    public_key_b64: String,
    paired_at_secs: u64,
    last_seen_at_secs: Option<u64>,
    kind: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientKeyDto {
    host_fingerprint: String,
    pinned_host_public_key_b64: String,
    private_key_b64: String,
    public_key_b64: String,
    name: Option<String>,
    paired_at_secs: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevocationDto {
    fingerprint: String,
    revoked_at_secs: u64,
}

fn payload_from_data(data: &StoreData) -> PayloadDto {
    PayloadDto {
        host_identity: data.host_identity.as_ref().map(|id| HostIdentityDto {
            private_key_b64: b64_encode(&*id.private_key),
            public_key_b64: id.public_key.to_b64(),
            fingerprint: id.fingerprint.as_str().to_string(),
            pin: id.pin.as_ref().map(|p| p.to_string()),
            created_at_secs: id.created_at_secs,
        }),
        credential: data.credential.as_ref().map(|c| CredentialDto {
            origin: c.origin.as_str(),
            value: c.value.to_string(),
        }),
        enrollment: data.enrollment.as_ref().map(|e| EnrollmentDto {
            origin: e.origin.as_str(),
            host_id: e.host_id.clone(),
            relay_url: e.relay_url.clone(),
            account: AccountDto {
                username: e.account.username.clone(),
                display_name: e.account.display_name.clone(),
            },
            host_name: e.host_name.clone(),
            fingerprint: e.fingerprint.as_str().to_string(),
            activated: e.activated,
            claim_expires_at: e.claim_expires_at.clone(),
            paused: e.paused,
        }),
        pin_guard: PinGuardDto {
            failed_pins: data.failed_pins,
            pin_locked: data.pin_locked,
        },
        paired_devices: data
            .paired_devices
            .iter()
            .map(|d| PairedDeviceDto {
                fingerprint: d.fingerprint.as_str().to_string(),
                name: d.name.clone(),
                public_key_b64: d.public_key.to_b64(),
                paired_at_secs: d.paired_at_secs,
                last_seen_at_secs: d.last_seen_at_secs,
                kind: d.kind.device_kind().to_string(),
            })
            .collect(),
        client_keys: data
            .client_keys
            .iter()
            .map(|k| ClientKeyDto {
                host_fingerprint: k.host_fingerprint.as_str().to_string(),
                pinned_host_public_key_b64: k.pinned_host_public_key.to_b64(),
                private_key_b64: b64_encode(&*k.private_key),
                public_key_b64: k.public_key.to_b64(),
                name: k.name.clone(),
                paired_at_secs: k.paired_at_secs,
            })
            .collect(),
        revoked_paired_devices: data
            .revoked_paired_devices
            .iter()
            .map(revocation_dto)
            .collect(),
        revoked_client_keys: data
            .revoked_client_keys
            .iter()
            .map(revocation_dto)
            .collect(),
    }
}

fn revocation_dto(r: &Revocation) -> RevocationDto {
    RevocationDto {
        fingerprint: r.fingerprint.as_str().to_string(),
        revoked_at_secs: r.revoked_at_secs,
    }
}

/// Wipe the secret-bearing strings of a DTO after use.
fn zeroize_payload(payload: &mut PayloadDto) {
    if let Some(id) = &mut payload.host_identity {
        id.private_key_b64.zeroize();
        if let Some(pin) = &mut id.pin {
            pin.zeroize();
        }
    }
    if let Some(credential) = &mut payload.credential {
        credential.value.zeroize();
    }
    for key in &mut payload.client_keys {
        key.private_key_b64.zeroize();
    }
}

fn checksum_hex(payload: &PayloadDto) -> IdentityStoreResult<String> {
    let mut bytes = serde_json::to_vec(payload).map_err(|_| {
        IdentityStoreError::Validation("store serialization failed")
    })?;
    let digest = Sha256::digest(&bytes);
    bytes.zeroize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}

fn serialize_store(data: &StoreData, generation: u64) -> IdentityStoreResult<Vec<u8>> {
    let mut payload = payload_from_data(data);
    let checksum = checksum_hex(&payload)?;
    let envelope = EnvelopeDto {
        format: STORE_FORMAT.to_string(),
        version: STORE_FORMAT_VERSION,
        generation,
        checksum,
        payload,
    };
    let mut bytes = serde_json::to_vec_pretty(&envelope).map_err(|_| {
        IdentityStoreError::Validation("store serialization failed")
    })?;
    // The envelope owns the payload DTO; wipe its secrets now
    // that the file bytes exist.
    let mut envelope = envelope;
    zeroize_payload(&mut envelope.payload);
    bytes.push(b'\n');
    Ok(bytes)
}

// DTO -> runtime. Every failure is a static corruption reason;
// secret strings are zeroized as they are consumed.
fn data_from_payload(mut payload: PayloadDto) -> Result<StoreData, &'static str> {
    let host_identity = match payload.host_identity.take() {
        Some(mut dto) => {
            let private_key = decode_key32(&dto.private_key_b64);
            dto.private_key_b64.zeroize();
            let pin = dto.pin.take().map(Zeroizing::new);
            Some(HostIdentityRecord {
                private_key: Zeroizing::new(private_key?),
                public_key: decode_public_key(&dto.public_key_b64)?,
                fingerprint: Fingerprint::parse(&dto.fingerprint)
                    .map_err(|_| "host fingerprint malformed")?,
                pin,
                created_at_secs: dto.created_at_secs,
            })
        }
        None => None,
    };
    let credential = match payload.credential.take() {
        Some(mut dto) => {
            let origin = parse_canonical_origin(&dto.origin)?;
            let value = Zeroizing::new(std::mem::take(&mut dto.value));
            Some(StoredCredential { origin, value })
        }
        None => None,
    };
    let enrollment = match payload.enrollment.take() {
        Some(dto) => Some(EnrollmentRecord {
            origin: parse_canonical_origin(&dto.origin)?,
            host_id: dto.host_id,
            relay_url: dto.relay_url,
            account: Account {
                username: dto.account.username,
                display_name: dto.account.display_name,
            },
            host_name: dto.host_name,
            fingerprint: Fingerprint::parse(&dto.fingerprint)
                .map_err(|_| "enrollment fingerprint malformed")?,
            activated: dto.activated,
            claim_expires_at: dto.claim_expires_at,
            paused: dto.paused,
        }),
        None => None,
    };
    let mut paired_devices = Vec::with_capacity(payload.paired_devices.len());
    for dto in payload.paired_devices.drain(..) {
        let kind = match dto.kind.as_str() {
            "computer" => ClientKind::Runner,
            "phone" => ClientKind::Ios,
            "unknown" => ClientKind::Unknown,
            _ => return Err("paired device kind unknown"),
        };
        paired_devices.push(PairedDevice {
            fingerprint: Fingerprint::parse(&dto.fingerprint)
                .map_err(|_| "paired device fingerprint malformed")?,
            name: dto.name,
            public_key: decode_public_key(&dto.public_key_b64)?,
            paired_at_secs: dto.paired_at_secs,
            last_seen_at_secs: dto.last_seen_at_secs,
            kind,
        });
    }
    let mut client_keys = Vec::with_capacity(payload.client_keys.len());
    for mut dto in payload.client_keys.drain(..) {
        let private_key = decode_key32(&dto.private_key_b64);
        dto.private_key_b64.zeroize();
        client_keys.push(ClientKeyRecord {
            host_fingerprint: Fingerprint::parse(&dto.host_fingerprint)
                .map_err(|_| "client key host fingerprint malformed")?,
            pinned_host_public_key: decode_public_key(
                &dto.pinned_host_public_key_b64,
            )?,
            private_key: Zeroizing::new(private_key?),
            public_key: decode_public_key(&dto.public_key_b64)?,
            name: dto.name,
            paired_at_secs: dto.paired_at_secs,
        });
    }
    let revoked_paired_devices =
        revocations_from_dtos(payload.revoked_paired_devices.drain(..).collect())?;
    let revoked_client_keys =
        revocations_from_dtos(payload.revoked_client_keys.drain(..).collect())?;
    let data = StoreData {
        host_identity,
        credential,
        enrollment,
        failed_pins: payload.pin_guard.failed_pins,
        pin_locked: payload.pin_guard.pin_locked,
        paired_devices,
        client_keys,
        revoked_paired_devices,
        revoked_client_keys,
    };
    validate_data(&data)?;
    Ok(data)
}

fn revocations_from_dtos(dtos: Vec<RevocationDto>) -> Result<Vec<Revocation>, &'static str> {
    dtos.into_iter()
        .map(|dto| {
            Ok(Revocation {
                fingerprint: Fingerprint::parse(&dto.fingerprint)
                    .map_err(|_| "revocation fingerprint malformed")?,
                revoked_at_secs: dto.revoked_at_secs,
            })
        })
        .collect()
}

/// Canonical base64 of exactly 32 bytes (re-encoding must
/// reproduce the stored string, rejecting whitespace,
/// missing padding and non-canonical trailing bits).
fn decode_key32(s: &str) -> Result<[u8; 32], &'static str> {
    let bytes = b64_decode(s).map_err(|_| "key is not valid base64")?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "key is not 32 bytes")?;
    if b64_encode(&key) != s {
        return Err("key base64 is not canonical");
    }
    Ok(key)
}

fn decode_public_key(s: &str) -> Result<PublicKey32, &'static str> {
    Ok(PublicKey32(decode_key32(s)?))
}

fn parse_canonical_origin(s: &str) -> Result<Origin, &'static str> {
    let origin = Origin::parse(s).map_err(|_| "origin malformed")?;
    if origin.as_str() != s {
        return Err("origin is not canonical");
    }
    Ok(origin)
}

// ---------------------------------------------------------------------
// Filesystem: read candidates, atomic persist, quarantine
// ---------------------------------------------------------------------

enum Candidate {
    Missing,
    Valid { data: StoreData, generation: u64 },
    Corrupt { reason: &'static str },
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".bak");
    path.with_file_name(name)
}

fn parent_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// If the parent directory exists it must be a real directory
/// (not a symlink) and, on Unix, not other-writable (the
/// upstream Linux secret-store rule, 02 §7).
fn check_parent_dir(path: &Path) -> IdentityStoreResult<()> {
    let dir = parent_dir(path);
    let meta = match std::fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_err("stat store directory")(e)),
    };
    if meta.file_type().is_symlink() {
        return Err(IdentityStoreError::SymlinkRefused { path: dir });
    }
    if !meta.is_dir() {
        return Err(IdentityStoreError::Validation(
            "store parent is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode() & 0o7777;
        if mode & 0o002 != 0 {
            return Err(IdentityStoreError::InsecurePermissions { path: dir, mode });
        }
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> IdentityStoreResult<PathBuf> {
    let dir = parent_dir(path);
    let existed = dir.exists();
    if !existed {
        std::fs::create_dir_all(&dir).map_err(io_err("create store directory"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // We created it for secrets: owner-only. An
            // existing directory's mode is checked, never
            // silently changed.
            let _ = std::fs::set_permissions(
                &dir,
                std::fs::Permissions::from_mode(0o700),
            );
        }
    }
    check_parent_dir(path)?;
    Ok(dir)
}

fn read_candidate(path: &Path) -> IdentityStoreResult<Candidate> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Candidate::Missing);
        }
        Err(e) => return Err(io_err("stat store file")(e)),
    };
    if meta.file_type().is_symlink() {
        return Err(IdentityStoreError::SymlinkRefused {
            path: path.to_path_buf(),
        });
    }
    if !meta.is_file() {
        return Ok(Candidate::Corrupt {
            reason: "store path is not a regular file",
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode() & 0o7777;
        if mode & 0o077 != 0 {
            return Err(IdentityStoreError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
            });
        }
    }
    if meta.len() > MAX_STORE_BYTES {
        return Ok(Candidate::Corrupt { reason: "store file too large" });
    }
    let mut bytes = std::fs::read(path).map_err(io_err("read store file"))?;
    let candidate = parse_store_bytes(path, &bytes);
    bytes.zeroize();
    candidate
}

fn parse_store_bytes(path: &Path, bytes: &[u8]) -> IdentityStoreResult<Candidate> {
    // Peek at format/version first so a foreign or newer file
    // is a hard error (preserved), not "corruption" we might
    // recover over from an older backup.
    let peek: serde_json::Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_) => {
            return Ok(Candidate::Corrupt {
                reason: "not valid JSON",
            });
        }
    };
    match peek.get("format").and_then(|v| v.as_str()) {
        Some(format) if format == STORE_FORMAT => {}
        _ => {
            return Err(IdentityStoreError::UnsupportedFormat {
                path: path.to_path_buf(),
            });
        }
    }
    match peek.get("version").and_then(|v| v.as_u64()) {
        Some(version) if version == STORE_FORMAT_VERSION => {}
        Some(version) => {
            return Err(IdentityStoreError::UnsupportedVersion { found: version });
        }
        None => {
            return Ok(Candidate::Corrupt {
                reason: "envelope version missing or not a number",
            });
        }
    }
    drop(peek);
    let mut envelope: EnvelopeDto = match serde_json::from_slice(bytes) {
        Ok(envelope) => envelope,
        Err(_) => {
            return Ok(Candidate::Corrupt {
                reason: "envelope does not match the v1 schema",
            });
        }
    };
    if envelope.generation == 0 {
        zeroize_payload(&mut envelope.payload);
        return Ok(Candidate::Corrupt { reason: "generation is zero" });
    }
    let expected = match checksum_hex(&envelope.payload) {
        Ok(hex) => hex,
        Err(_) => {
            zeroize_payload(&mut envelope.payload);
            return Ok(Candidate::Corrupt {
                reason: "payload cannot be re-serialized",
            });
        }
    };
    if envelope.checksum != expected {
        zeroize_payload(&mut envelope.payload);
        return Ok(Candidate::Corrupt { reason: "checksum mismatch" });
    }
    let generation = envelope.generation;
    match data_from_payload(envelope.payload) {
        Ok(data) => Ok(Candidate::Valid { data, generation }),
        Err(reason) => Ok(Candidate::Corrupt { reason }),
    }
}

/// Persist `data` at `generation`: backup first, then main,
/// each an atomic temp+fsync+rename (see module docs).
fn persist(path: &Path, data: &StoreData, generation: u64) -> IdentityStoreResult<()> {
    let dir = ensure_parent_dir(path)?;
    for target in [backup_path(path), path.to_path_buf()] {
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(IdentityStoreError::SymlinkRefused { path: target });
            }
        }
    }
    let mut bytes = serialize_store(data, generation)?;
    let result = write_atomic(&dir, &backup_path(path), &bytes)
        .and_then(|_| write_atomic(&dir, path, &bytes));
    bytes.zeroize();
    result?;
    #[cfg(unix)]
    {
        // Best effort: make the renames themselves durable.
        if let Ok(dir_file) = std::fs::File::open(&dir) {
            let _ = dir_file.sync_all();
        }
    }
    Ok(())
}

fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> IdentityStoreResult<()> {
    static COUNTER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE_NAME.to_string());
    let tmp = dir.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    let write_tmp = || -> IdentityStoreResult<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(io_err("create store temp file"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Mode at creation is umask-filtered; force 0600
            // before any secret bytes are written.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(io_err("restrict store temp file permissions"))?;
        }
        file.write_all(bytes).map_err(io_err("write store temp file"))?;
        file.sync_all().map_err(io_err("fsync store temp file"))?;
        Ok(())
    };
    if let Err(e) = write_tmp() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_err("replace store file")(e)
    })
}

/// Move `path` aside as `<name>.bad-<pid>-<n>` (first free
/// suffix), preserving its bytes exactly.
fn quarantine_file(path: &Path) -> IdentityStoreResult<PathBuf> {
    static COUNTER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE_NAME.to_string());
    for _ in 0..1000 {
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let quarantined = parent_dir(path)
            .join(format!("{file_name}.bad-{}-{seq}", std::process::id()));
        if quarantined.exists() {
            continue;
        }
        std::fs::rename(path, &quarantined)
            .map_err(io_err("quarantine corrupt store file"))?;
        return Ok(quarantined);
    }
    Err(IdentityStoreError::Validation(
        "cannot find a free quarantine file name",
    ))
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-identity-store-test-{}-{tag}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store_path(dir: &Path) -> PathBuf {
        dir.join(STORE_FILE_NAME)
    }

    fn test_credential() -> String {
        format!("rhc_{}", "a".repeat(43))
    }

    fn approved() -> ApprovedEnrollment {
        ApprovedEnrollment {
            host_id: "host-1".to_string(),
            relay_url: Origin::default_hub().relay_host_url(),
            account: Account {
                username: "boss".to_string(),
                display_name: "Boss".to_string(),
            },
            claim_expires_at: "2027-01-02T00:00:00Z".to_string(),
        }
    }

    fn write_private(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
    }

    #[test]
    fn fresh_open_writes_nothing_and_identity_persists() {
        let dir = temp_dir("fresh");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        assert_eq!(store.recovery_report().source, RecoverySource::Fresh);
        assert_eq!(store.generation(), 0);
        assert!(store.host_identity().is_none());
        assert!(!path.exists(), "open must not write");

        let view = store.load_or_create_host_identity(100).unwrap();
        assert_eq!(view.created_at_secs, 100);
        assert!(!view.has_pin);
        assert_eq!(fingerprint_of(&view.public_key), view.fingerprint);
        let private = store.host_private_key().unwrap();
        assert_eq!(public_from_private(&private), view.public_key);
        assert!(path.exists());
        assert!(backup_path(&path).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for file in [&path, &backup_path(&path)] {
                let mode = std::fs::metadata(file).unwrap().mode() & 0o777;
                assert_eq!(mode, 0o600, "{}", file.display());
            }
        }
        // No temp files left behind by atomic writes.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp-"), "leftover temp {name}");
        }

        let reopened = IdentityStore::open(&path).unwrap();
        assert_eq!(reopened.recovery_report().source, RecoverySource::Main);
        assert_eq!(reopened.host_identity().unwrap(), view);
        // load_or_create on an existing identity is stable.
        let mut reopened = reopened;
        let again = reopened.load_or_create_host_identity(200).unwrap();
        assert_eq!(again, view);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_provision_refused_and_reset_clears_host_side_state() {
        let dir = temp_dir("reset");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        let first = generate_static_keypair().unwrap();
        let view = store.provision_host_identity(&first, 10).unwrap();
        // Same key again: no-op. Different key: refused.
        assert_eq!(store.provision_host_identity(&first, 11).unwrap(), view);
        let other = generate_static_keypair().unwrap();
        assert!(matches!(
            store.provision_host_identity(&other, 12),
            Err(IdentityStoreError::AlreadyProvisioned)
        ));

        store.set_pin("731905").unwrap();
        let device_key = generate_static_keypair().unwrap();
        let device = store
            .trust_paired_device(device_key.public, "phone", ClientKind::Ios, 20)
            .unwrap();
        store
            .store_enrollment(
                &Origin::default_hub(),
                &approved(),
                &test_credential(),
                true,
            )
            .unwrap();
        let client_key = generate_static_keypair().unwrap();
        let remote_host = generate_static_keypair().unwrap();
        store
            .store_client_key(&client_key, remote_host.public, Some("HP"), 21)
            .unwrap();

        assert!(matches!(
            store.reset_host_identity(false, 30),
            Err(IdentityStoreError::ConfirmationRequired)
        ));
        let new_view = store.reset_host_identity(true, 30).unwrap();
        assert_ne!(new_view.fingerprint, view.fingerprint);
        assert!(!store.has_pin());
        assert!(store.enrollment().is_none());
        assert!(store
            .credential_for_origin(&Origin::default_hub())
            .is_none());
        assert!(store.paired_devices().is_empty());
        assert!(store.is_paired_device_revoked(&device.fingerprint));
        // Client keys for other hosts survive a host reset.
        assert_eq!(store.client_keys().len(), 1);

        let reopened = IdentityStore::open(&path).unwrap();
        assert_eq!(reopened.host_identity().unwrap(), new_view);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_roundtrip_origin_binding_and_logout() {
        let dir = temp_dir("enrollment");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        // Enrollment before identity is refused.
        assert!(matches!(
            store.store_enrollment(
                &Origin::default_hub(),
                &approved(),
                &test_credential(),
                false,
            ),
            Err(IdentityStoreError::HostIdentityMissing)
        ));
        store.load_or_create_host_identity(1).unwrap();
        assert!(matches!(
            store.store_enrollment(
                &Origin::default_hub(),
                &approved(),
                "not-a-credential",
                false,
            ),
            Err(IdentityStoreError::InvalidCredential)
        ));
        let origin = Origin::default_hub();
        let reference = store
            .store_enrollment(&origin, &approved(), &test_credential(), false)
            .unwrap();
        assert_eq!(reference.store_key(), origin.as_str());
        assert_eq!(
            store.credential_for_origin(&origin).unwrap().as_str(),
            test_credential()
        );
        let other_origin = Origin::parse("https://example.com").unwrap();
        assert!(store.credential_for_origin(&other_origin).is_none());
        assert!(store.credential_ref(&other_origin).is_none());
        // A second origin is refused until logout.
        let mut other_approved = approved();
        other_approved.relay_url = other_origin.relay_host_url();
        assert!(matches!(
            store.store_enrollment(
                &other_origin,
                &other_approved,
                &test_credential(),
                false,
            ),
            Err(IdentityStoreError::OriginMismatch)
        ));

        store.mark_enrollment_activated(Some("HP")).unwrap();
        store.set_enrollment_paused(true).unwrap();
        let reopened = IdentityStore::open(&path).unwrap();
        let view = reopened.enrollment().unwrap();
        assert_eq!(view.host_id, "host-1");
        assert_eq!(view.host_name.as_deref(), Some("HP"));
        assert!(view.activated && view.paused && view.has_credential);
        assert_eq!(
            view.fingerprint,
            reopened.host_identity().unwrap().fingerprint
        );

        // Paused-at-store (account confirmation pending):
        // the record lands paused in the same write.
        let mut reopened = reopened;
        reopened
            .store_enrollment_paused(
                &origin, &approved(), &test_credential(), false, true)
            .unwrap();
        let view = reopened.enrollment().unwrap();
        assert!(view.paused && !view.activated);
        assert!(reopened.delete_enrollment().unwrap());
        assert!(!reopened.delete_enrollment().unwrap());
        assert!(reopened.enrollment().is_none());
        assert!(reopened.credential_for_origin(&origin).is_none());
        // Identity survives logout (fingerprint stable).
        assert!(reopened.host_identity().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_lifecycle_lockout_and_persistence() {
        let dir = temp_dir("pin");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        assert_eq!(store.record_pin_failure().unwrap(), RejectReason::NoPin);
        store.load_or_create_host_identity(1).unwrap();
        assert!(matches!(
            store.set_pin("12345"),
            Err(IdentityStoreError::InvalidPin)
        ));
        assert!(matches!(
            store.set_pin("12345a"),
            Err(IdentityStoreError::InvalidPin)
        ));
        // Weak PINs warn (true) but are accepted.
        assert!(store.set_pin("123456").unwrap());
        assert!(store.has_pin());
        assert_eq!(store.pin().unwrap().as_str(), "123456");

        for _ in 0..PIN_MAX_FAILURES - 1 {
            assert_eq!(
                store.record_pin_failure().unwrap(),
                RejectReason::WrongPin
            );
        }
        assert_eq!(
            store.record_pin_failure().unwrap(),
            RejectReason::PinLocked
        );
        // Locked: further failures do not increment.
        assert_eq!(
            store.record_pin_failure().unwrap(),
            RejectReason::PinLocked
        );
        assert_eq!(store.pin_guard().failed_pins, PIN_MAX_FAILURES);
        assert!(store.pin_guard().pin_locked);

        // Lock survives restart.
        let mut reopened = IdentityStore::open(&path).unwrap();
        assert!(reopened.pin_guard().pin_locked);
        reopened.unlock_pin().unwrap();
        assert_eq!(reopened.pin_guard().failed_pins, 0);
        // Success clears a partial counter.
        reopened.record_pin_failure().unwrap();
        reopened.record_pin_failure().unwrap();
        reopened.record_pin_success().unwrap();
        assert_eq!(reopened.pin_guard().failed_pins, 0);
        // Changing the PIN also resets the guard.
        reopened.record_pin_failure().unwrap();
        assert!(!reopened.set_pin("731905").unwrap());
        assert_eq!(reopened.pin_guard().failed_pins, 0);
        assert!(reopened.clear_pin().unwrap());
        assert!(!reopened.clear_pin().unwrap());
        assert_eq!(
            reopened.record_pin_failure().unwrap(),
            RejectReason::NoPin
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paired_devices_trust_touch_and_revocation() {
        let dir = temp_dir("trust");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        let device_key = generate_static_keypair().unwrap();
        assert!(matches!(
            store.trust_paired_device(device_key.public, "", ClientKind::Ios, 10),
            Err(IdentityStoreError::InvalidDeviceName)
        ));
        let device = store
            .trust_paired_device(device_key.public, "phone", ClientKind::Ios, 10)
            .unwrap();
        assert_eq!(device.fingerprint, fingerprint_of(&device_key.public));
        assert!(store.is_trusted_public_key(&device_key.public));
        assert_eq!(device.kind.device_kind(), "phone");

        // Re-pairing updates name/kind, keeps paired_at.
        let updated = store
            .trust_paired_device(device_key.public, "phone-2", ClientKind::Ios, 15)
            .unwrap();
        assert_eq!(updated.name, "phone-2");
        assert_eq!(updated.paired_at_secs, 10);
        assert_eq!(updated.last_seen_at_secs, Some(15));

        // Touch is monotonic and a stale touch writes nothing.
        let generation = store.generation();
        assert!(store.touch_paired_device(&device.fingerprint, 12).unwrap());
        assert_eq!(store.generation(), generation);
        assert!(store.touch_paired_device(&device.fingerprint, 20).unwrap());
        assert_eq!(
            store.paired_device(&device.fingerprint).unwrap().last_seen_at_secs,
            Some(20)
        );
        let unknown = fingerprint_of(&generate_static_keypair().unwrap().public);
        assert!(!store.touch_paired_device(&unknown, 20).unwrap());

        // Revocation: trust gone, tombstone kept, idempotent.
        assert!(store.revoke_paired_device(&device.fingerprint, 30).unwrap());
        assert!(!store.is_trusted_public_key(&device_key.public));
        assert!(store.is_paired_device_revoked(&device.fingerprint));
        assert!(!store.revoke_paired_device(&device.fingerprint, 31).unwrap());

        let mut reopened = IdentityStore::open(&path).unwrap();
        assert!(reopened.paired_devices().is_empty());
        assert!(reopened.is_paired_device_revoked(&device.fingerprint));
        // Explicit re-pairing clears the tombstone.
        reopened
            .trust_paired_device(device_key.public, "phone", ClientKind::Ios, 40)
            .unwrap();
        assert!(!reopened.is_paired_device_revoked(&device.fingerprint));
        assert_eq!(reopened.revoke_all_paired_devices(50).unwrap(), 1);
        assert!(reopened.paired_devices().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_keys_per_host_replace_and_revocation() {
        let dir = temp_dir("client-keys");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        let host_a = generate_static_keypair().unwrap();
        let host_b = generate_static_keypair().unwrap();
        let key_a = generate_static_keypair().unwrap();
        let key_b = generate_static_keypair().unwrap();
        let view_a = store
            .store_client_key(&key_a, host_a.public, Some("HP"), 10)
            .unwrap();
        assert_eq!(view_a.host_fingerprint, fingerprint_of(&host_a.public));
        assert_eq!(view_a.pinned_host_public_key, host_a.public);
        store
            .store_client_key(&key_b, host_b.public, None, 11)
            .unwrap();
        assert_eq!(store.client_keys().len(), 2);
        assert_eq!(
            *store.client_private_key(&view_a.host_fingerprint).unwrap(),
            *key_a.private
        );
        let reference = store.client_key_ref(&view_a.host_fingerprint).unwrap();
        assert_eq!(reference.pinned_host_public_key, host_a.public);

        // Re-pairing host A replaces its key pair in place.
        let key_a2 = generate_static_keypair().unwrap();
        let view_a2 = store
            .store_client_key(&key_a2, host_a.public, Some("HP"), 20)
            .unwrap();
        assert_eq!(view_a2.public_key, key_a2.public);
        assert_eq!(store.client_keys().len(), 2);

        // Revoking A leaves B untouched.
        assert!(store.revoke_client_key(&view_a.host_fingerprint, 30).unwrap());
        assert!(store.client_key(&view_a.host_fingerprint).is_none());
        assert!(store.is_client_key_revoked(&view_a.host_fingerprint));
        assert_eq!(store.client_keys().len(), 1);

        let mut reopened = IdentityStore::open(&path).unwrap();
        assert_eq!(reopened.client_keys().len(), 1);
        assert_eq!(reopened.revoke_all_client_keys(40).unwrap(), 1);
        assert!(reopened.client_keys().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_main_recovers_from_backup_and_quarantines() {
        let dir = temp_dir("corrupt-main");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        let view = store.load_or_create_host_identity(1).unwrap();
        store.set_pin("731905").unwrap();
        drop(store);

        write_private(&path, b"{not json");
        let mut recovered = IdentityStore::open(&path).unwrap();
        let report = recovered.recovery_report().clone();
        assert_eq!(report.source, RecoverySource::Backup);
        let quarantined = report.quarantined_path.expect("corrupt main kept");
        assert_eq!(std::fs::read(&quarantined).unwrap(), b"{not json");
        assert_eq!(recovered.host_identity().unwrap().fingerprint, view.fingerprint);
        assert!(recovered.has_pin());
        // Main was restored; the store keeps working.
        recovered.clear_pin().unwrap();
        let reopened = IdentityStore::open(&path).unwrap();
        assert_eq!(reopened.recovery_report().source, RecoverySource::Main);
        assert!(!reopened.has_pin());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_main_recovers_from_backup() {
        let dir = temp_dir("missing-main");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        let view = store.load_or_create_host_identity(1).unwrap();
        drop(store);
        std::fs::remove_file(&path).unwrap();
        let recovered = IdentityStore::open(&path).unwrap();
        assert_eq!(recovered.recovery_report().source, RecoverySource::Backup);
        assert_eq!(recovered.host_identity().unwrap().fingerprint, view.fingerprint);
        assert!(path.exists(), "main restored from backup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_backup_completes_interrupted_save() {
        let dir = temp_dir("newer-backup");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        let old_main = std::fs::read(&path).unwrap();
        store.set_pin("731905").unwrap();
        let generation = store.generation();
        drop(store);
        // Simulate a crash after the backup rename but before
        // the main rename of the set_pin save.
        write_private(&path, &old_main);
        let recovered = IdentityStore::open(&path).unwrap();
        assert_eq!(recovered.recovery_report().source, RecoverySource::Backup);
        assert_eq!(recovered.generation(), generation);
        assert!(recovered.has_pin());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_main_and_backup_refuse_preserve_and_explicit_reset() {
        let dir = temp_dir("corrupt-both");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        drop(store);
        write_private(&path, b"garbage-main");
        write_private(&backup_path(&path), b"garbage-backup");

        assert!(matches!(
            IdentityStore::open(&path),
            Err(IdentityStoreError::Corrupt { .. })
        ));
        // Nothing was overwritten or regenerated.
        assert_eq!(std::fs::read(&path).unwrap(), b"garbage-main");
        assert_eq!(
            std::fs::read(backup_path(&path)).unwrap(),
            b"garbage-backup"
        );
        assert!(matches!(
            IdentityStore::quarantine_corrupt_files(&path, false),
            Err(IdentityStoreError::ConfirmationRequired)
        ));
        let moved = IdentityStore::quarantine_corrupt_files(&path, true).unwrap();
        assert_eq!(moved.len(), 2);
        for file in &moved {
            assert!(file.exists());
        }
        assert!(!path.exists());
        let fresh = IdentityStore::open(&path).unwrap();
        assert_eq!(fresh.recovery_report().source, RecoverySource::Fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksum_tamper_and_semantic_corruption_recover_from_backup() {
        let dir = temp_dir("tamper");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        store
            .store_enrollment(
                &Origin::default_hub(),
                &approved(),
                &test_credential(),
                true,
            )
            .unwrap();
        drop(store);

        // Same-length edit: checksum no longer matches.
        let text = std::fs::read_to_string(&path).unwrap();
        write_private(&path, text.replace("host-1", "host-2").as_bytes());
        let recovered = IdentityStore::open(&path).unwrap();
        assert_eq!(recovered.recovery_report().source, RecoverySource::Backup);
        assert_eq!(recovered.enrollment().unwrap().host_id, "host-1");
        drop(recovered);

        // Semantic corruption with a *valid* checksum: stored
        // fingerprint no longer matches the stored key.
        let bytes = std::fs::read(&path).unwrap();
        let mut envelope: EnvelopeDto = serde_json::from_slice(&bytes).unwrap();
        let other = generate_static_keypair().unwrap();
        envelope.payload.host_identity.as_mut().unwrap().fingerprint =
            fingerprint_of(&other.public).as_str().to_string();
        envelope.checksum = checksum_hex(&envelope.payload).unwrap();
        write_private(&path, &serde_json::to_vec_pretty(&envelope).unwrap());
        let recovered = IdentityStore::open(&path).unwrap();
        assert_eq!(recovered.recovery_report().source, RecoverySource::Backup);
        assert_eq!(recovered.enrollment().unwrap().host_id, "host-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_version_and_foreign_format_are_preserved() {
        let dir = temp_dir("version");
        let path = store_path(&dir);
        let newer = format!(
            "{{\"format\":\"{STORE_FORMAT}\",\"version\":2,\
             \"generation\":1,\"checksum\":\"x\",\"payload\":{{}}}}"
        );
        write_private(&path, newer.as_bytes());
        assert!(matches!(
            IdentityStore::open(&path),
            Err(IdentityStoreError::UnsupportedVersion { found: 2 })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);

        write_private(&path, br#"{"format":"something-else","version":1}"#);
        assert!(matches!(
            IdentityStore::open(&path),
            Err(IdentityStoreError::UnsupportedFormat { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn insecure_permissions_and_symlink_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("permissions");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        drop(store);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(matches!(
            IdentityStore::open(&path),
            Err(IdentityStoreError::InsecurePermissions { .. })
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(IdentityStore::open(&path).is_ok());

        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(
            IdentityStore::open(&link),
            Err(IdentityStoreError::SymlinkRefused { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_output_redacts_all_secrets() {
        let dir = temp_dir("redaction");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        store.set_pin("731905").unwrap();
        store
            .store_enrollment(
                &Origin::default_hub(),
                &approved(),
                &test_credential(),
                true,
            )
            .unwrap();
        let host = generate_static_keypair().unwrap();
        let client_key = generate_static_keypair().unwrap();
        store
            .store_client_key(&client_key, host.public, Some("HP"), 2)
            .unwrap();

        let host_private_b64 = b64_encode(&*store.host_private_key().unwrap());
        let client_private_b64 = b64_encode(&*client_key.private);
        for rendered in [
            format!("{store:?}"),
            format!("{:?}", store.data),
            format!("{:?}", store.host_identity().unwrap()),
            format!("{:?}", store.enrollment().unwrap()),
            format!("{:?}", store.client_keys()),
        ] {
            assert!(!rendered.contains(&test_credential()), "{rendered}");
            assert!(!rendered.contains(&host_private_b64), "{rendered}");
            assert!(!rendered.contains(&client_private_b64), "{rendered}");
            assert!(!rendered.contains("731905"), "{rendered}");
        }
        assert!(format!("{store:?}").contains("<redacted>"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_store_trait_surface() {
        let dir = temp_dir("trait");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        let view = store.load_or_create_host_identity(1).unwrap();
        match SecretStore::load_host_identity(&store).unwrap() {
            HostIdentity::Provisioned { fingerprint, .. } => {
                assert_eq!(fingerprint, view.fingerprint);
            }
            HostIdentity::Unprovisioned => panic!("identity must be provisioned"),
        }
        let origin = Origin::default_hub();
        assert!(SecretStore::load_credential(&store, &origin)
            .unwrap()
            .is_none());
        SecretStore::store_credential(&mut store, &origin, &test_credential())
            .unwrap();
        assert!(SecretStore::load_credential(&store, &origin)
            .unwrap()
            .is_some());
        assert_eq!(
            store.credential_for_origin(&origin).unwrap().as_str(),
            test_credential()
        );
        let host = generate_static_keypair().unwrap();
        let client_key = generate_static_keypair().unwrap();
        let client_view = store
            .store_client_key(&client_key, host.public, None, 2)
            .unwrap();
        let reference =
            SecretStore::load_client_key(&store, &client_view.host_fingerprint)
                .unwrap()
                .expect("client key present");
        assert_eq!(reference.pinned_host_public_key, host.public);
        SecretStore::delete_credential(&mut store, &origin).unwrap();
        assert!(store.credential_for_origin(&origin).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_matches_main_generation_after_mutations() {
        let dir = temp_dir("generations");
        let path = store_path(&dir);
        let mut store = IdentityStore::open(&path).unwrap();
        store.load_or_create_host_identity(1).unwrap();
        store.set_pin("731905").unwrap();
        store.record_pin_failure().unwrap();
        let generation = store.generation();
        assert_eq!(generation, 3);
        for file in [&path, &backup_path(&path)] {
            let envelope: EnvelopeDto =
                serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            assert_eq!(envelope.format, STORE_FORMAT);
            assert_eq!(envelope.version, STORE_FORMAT_VERSION);
            assert_eq!(envelope.generation, generation);
            assert_eq!(envelope.checksum.len(), 64);
        }
        // A no-op mutation writes nothing and keeps generation.
        store.record_pin_success().unwrap();
        let generation = store.generation();
        store.record_pin_success().unwrap();
        assert_eq!(store.generation(), generation);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
