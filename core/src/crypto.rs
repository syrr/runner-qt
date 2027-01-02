//! Real Noise + CPace for the own-daemon channel (02 §6).
//!
//! This module is the crypto implementation behind the traits in
//! [`crate::hub`]: Noise IK (reconnect) and Noise XXpsk3
//! (pairing), both `25519_ChaChaPoly_SHA256` via `snow`, and
//! CPace over ristretto255 (draft-irtf-cfrg-cpace, SHA-512)
//! via `curve25519-dalek` + `sha2`. It is *not wired in yet*:
//! `lib.rs` does not declare it and `core/Cargo.toml` does not
//! carry the dependencies yet (integration is a separately
//! reviewed step), so nothing here runs in the shipped client.
//!
//! Wire compatibility is pinned by unit tests against the
//! upstream vectors (`channel/vectors/{channel,cpace-b3}.json`,
//! see 02 §6): the CPace appendix B.3 vector and the full
//! pair/connect/record frames must reproduce byte-for-byte
//! before this code may carry a real channel.
//!
//! Protocol choices fixed here (02 §6.2/§6.3, do not relax):
//! * CPace `DSI = "CPaceRistretto255"`, `PRS` = the pairing
//!   secret bytes (6-digit PIN as ASCII, or the link secret
//!   string as sent), `CI` = the mode prologue
//!   (`runner-pair-v1` / `runner-pair-link-v1`), `SID` = the
//!   client's 16 random bytes, associated data empty on both
//!   sides, client is the CPace initiator. Modes never
//!   cross-try: the prologue is chosen by [`PairMode`] only.
//! * PSK for XXpsk3 is the first 32 bytes of the 64-byte ISK,
//!   mixed in at message 3 (`set_psk(3, …)`).
//! * IK prologue is `runner-connect-v1`; the initiator pins
//!   the host static key, the responder learns the client
//!   static key from message 1 and must check the trust table
//!   before writing message 2 (driver's job, 02 §6.3).
//!
//! Secret handling: private keys are borrowed as `&[u8; 32]`
//! (the caller owns the `Zeroizing` storage), generated keys
//! and the ISK are returned in `Zeroizing` wrappers, and
//! `Debug` is redacted everywhere secret material is held.
//! The raw ISK/PSK is never exposed: the only consumer is
//! [`NoiseSession::set_psk_from_isk`].
//!
//! Known trait gap: [`crate::hub::CPace`] cannot be
//! implemented from this module yet because
//! [`crate::hub::IskHandle`] has a private field and no
//! constructor/accessor. [`RistrettoCpace`] therefore mirrors
//! the trait's shape but returns this module's [`Isk`]; hub.rs
//! needs a `pub(crate)` `IskHandle` constructor (and the
//! driver a way to feed it to `set_psk`) before the trait can
//! be implemented as written. [`NoiseHandshake`] and
//! [`TransportCipher`] are implemented as-is; the handshake →
//! transport transition is the inherent
//! [`NoiseSession::into_transport`], which the trait does not
//! model.

use crate::hub::{
    Fingerprint, HubError, HubResult, NoiseHandshake, PairMode, PublicKey32,
    TransportCipher, NOISE_PATTERN_IK, NOISE_PATTERN_XXPSK3, PROLOGUE_CONNECT_IK,
};
use curve25519_dalek::{
    montgomery::MontgomeryPoint,
    ristretto::{CompressedRistretto, RistrettoPoint},
    scalar::Scalar,
    traits::IsIdentity,
};
use sha2::{Digest, Sha256, Sha512};
use std::fmt;
use zeroize::Zeroizing;

/// Largest Noise message (protocol limit); channel frames cap
/// lower (`MAX_FRAME_BYTES` in hub.rs), enforced by the driver.
const NOISE_MAX_MESSAGE: usize = 65_535;

// ---------------------------------------------------------------------
// Static identity keys (02 §3.1)
// ---------------------------------------------------------------------

/// A freshly generated X25519 static key pair. The private key
/// is the 32 raw bytes stored (base64) in the secret store;
/// the public key's fingerprint is the device's stable ID.
pub struct StaticKeypair {
    pub private: Zeroizing<[u8; 32]>,
    pub public: PublicKey32,
}
impl fmt::Debug for StaticKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StaticKeypair(<redacted>)")
    }
}

/// Generate a static key pair with snow's DH (same generator
/// upstream uses for host/client keys).
pub fn generate_static_keypair() -> HubResult<StaticKeypair> {
    let params: snow::params::NoiseParams = NOISE_PATTERN_IK
        .parse()
        .map_err(|_| HubError::CryptoFailed("noise params"))?;
    let keypair = snow::Builder::new(params)
        .generate_keypair()
        .map_err(|_| HubError::CryptoFailed("generate keypair"))?;
    let private: [u8; 32] = keypair
        .private
        .try_into()
        .map_err(|_| HubError::CryptoFailed("generate keypair"))?;
    let public: [u8; 32] = keypair
        .public
        .try_into()
        .map_err(|_| HubError::CryptoFailed("generate keypair"))?;
    Ok(StaticKeypair {
        private: Zeroizing::new(private),
        public: PublicKey32(public),
    })
}

/// Derive the X25519 public key for a stored private key
/// (clamped base-point multiplication, as Noise DH does).
pub fn public_from_private(private: &[u8; 32]) -> PublicKey32 {
    PublicKey32(MontgomeryPoint::mul_base_clamped(*private).0)
}

/// Fingerprint of a public key: first 10 bytes of
/// SHA-256(public key), grouped hex (02 §3.1).
pub fn fingerprint_of(public: &PublicKey32) -> Fingerprint {
    let digest = Sha256::digest(public.0);
    let mut compact = String::with_capacity(20);
    for byte in &digest[..10] {
        compact.push_str(&format!("{byte:02x}"));
    }
    // 20 lowercase hex chars always parse.
    Fingerprint::from_compact_hex(&compact).expect("fingerprint hex")
}

/// 16 random bytes for a pairing `sid` (client-chosen, 02 §6.2).
pub fn random_sid() -> HubResult<[u8; 16]> {
    let mut sid = [0u8; 16];
    getrandom::fill(&mut sid)
        .map_err(|_| HubError::CryptoFailed("random sid"))?;
    Ok(sid)
}

// ---------------------------------------------------------------------
// CPace over ristretto255 (02 §6.2)
// ---------------------------------------------------------------------

/// Which side of CPace this party is. The pairing client is
/// the initiator, the host the responder; the ISK transcript
/// orders the initiator's share first, so the roles must not
/// be swapped or the two sides derive different ISKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpaceRole {
    Initiator,
    Responder,
}

/// CPace output (64-byte ISK), held zeroizing and redacted.
/// The raw bytes are deliberately not exposed; feed it to
/// [`NoiseSession::set_psk_from_isk`].
pub struct Isk(Zeroizing<[u8; 64]>);
impl fmt::Debug for Isk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Isk(<redacted>)")
    }
}

/// One CPace party between `start` and `finish`. Holds the
/// secret scalar; `Debug` is redacted.
pub struct CpaceParty {
    scalar: Scalar,
    share: [u8; 32],
    sid: Vec<u8>,
    role: CpaceRole,
}
impl fmt::Debug for CpaceParty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CpaceParty(<redacted>)")
    }
}

/// CPace factory mirroring [`crate::hub::CPace`]'s shape (see
/// the module docs for why the trait itself cannot be
/// implemented yet). One instance per role; `start` draws a
/// fresh scalar from the OS RNG on every call.
#[derive(Debug, Clone, Copy)]
pub struct RistrettoCpace {
    role: CpaceRole,
}

impl RistrettoCpace {
    pub fn initiator() -> Self {
        Self { role: CpaceRole::Initiator }
    }
    pub fn responder() -> Self {
        Self { role: CpaceRole::Responder }
    }

    /// Start CPace for one pairing attempt. `secret` is the
    /// PRS bytes (PIN as ASCII / link secret string bytes),
    /// `prologue` the mode prologue (CI), `sid` the client's
    /// 16 random bytes. Returns the party state and this
    /// side's 32-byte share (`Ya`/`Yb`) to send to the peer.
    pub fn start(
        &self,
        secret: &[u8],
        prologue: &str,
        sid: &[u8; 16],
    ) -> HubResult<(CpaceParty, [u8; 32])> {
        let scalar = random_cpace_scalar()?;
        self.start_inner(secret, prologue, sid, scalar)
    }

    fn start_inner(
        &self,
        secret: &[u8],
        prologue: &str,
        sid: &[u8; 16],
        scalar: [u8; 32],
    ) -> HubResult<(CpaceParty, [u8; 32])> {
        let party =
            CpaceParty::new(secret, prologue.as_bytes(), sid, scalar, self.role)?;
        let share = party.share;
        Ok((party, share))
    }

    /// [`Self::start`] with a caller-supplied scalar, for the
    /// upstream test vectors only — hence `#[cfg(test)]`, so
    /// production code cannot pin the scalar and must go
    /// through [`Self::start`]'s fresh OS randomness. The
    /// scalar bytes are masked and reduced exactly as
    /// upstream does (`byte[31] &= 15`, mod group order, zero
    /// rejected).
    #[cfg(test)]
    pub(crate) fn start_with_scalar(
        &self,
        secret: &[u8],
        prologue: &str,
        sid: &[u8; 16],
        scalar: [u8; 32],
    ) -> HubResult<(CpaceParty, [u8; 32])> {
        self.start_inner(secret, prologue, sid, scalar)
    }

    /// Consume the peer share and derive the ISK. Rejects
    /// non-canonical/identity peer points and an identity
    /// shared point (all `badHandshake` upstream).
    pub fn finish(
        &self,
        party: CpaceParty,
        peer_share: &[u8; 32],
    ) -> HubResult<Isk> {
        party.finish(peer_share, b"", b"")
    }
}

/// Fresh CPace scalar bytes: OS random, top nibble masked,
/// never zero (upstream `random_cpace_scalar`).
fn random_cpace_scalar() -> HubResult<[u8; 32]> {
    loop {
        let mut scalar = [0u8; 32];
        getrandom::fill(&mut scalar)
            .map_err(|_| HubError::CryptoFailed("random cpace scalar"))?;
        scalar[31] &= 15;
        if scalar != [0u8; 32] {
            return Ok(scalar);
        }
    }
}

/// Length-value encoding of the CPace draft: each field is
/// prefixed with its length as unsigned LEB128.
fn lv(fields: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in fields {
        let mut len = field.len();
        loop {
            out.push((len & 127) as u8 | if len >= 128 { 128 } else { 0 });
            len >>= 7;
            if len == 0 {
                break;
            }
        }
        out.extend_from_slice(field);
    }
    out
}

/// `G = HashToGroup(DSI, PRS, CI, SID)`: SHA-512 over the
/// lv-encoded fields (zero-padded so `lv(DSI, PRS)` spans the
/// draft's 127-byte block), mapped to ristretto255 via
/// `from_uniform_bytes`.
fn cpace_generator(prs: &[u8], ci: &[u8], sid: &[u8]) -> RistrettoPoint {
    const DSI: &[u8] = b"CPaceRistretto255";
    let padding = vec![0u8; 127usize.saturating_sub(lv(&[DSI, prs]).len())];
    let hash = Sha512::digest(lv(&[DSI, prs, &padding, ci, sid]));
    RistrettoPoint::from_uniform_bytes(&hash.into())
}

impl CpaceParty {
    /// Core constructor with binary CI (the appendix B.3
    /// vector's CI is not a prologue string).
    fn new(
        prs: &[u8],
        ci: &[u8],
        sid: &[u8],
        mut scalar: [u8; 32],
        role: CpaceRole,
    ) -> HubResult<Self> {
        scalar[31] &= 15;
        let scalar = Scalar::from_bytes_mod_order(scalar);
        if scalar == Scalar::ZERO {
            return Err(HubError::CryptoFailed("cpace zero scalar"));
        }
        let share = (scalar * cpace_generator(prs, ci, sid))
            .compress()
            .to_bytes();
        Ok(Self { scalar, share, sid: sid.to_vec(), role })
    }

    /// Derive the ISK from the peer share. `ada`/`adb` are the
    /// initiator/responder associated data — always empty in
    /// this protocol; parameters exist for the B.3 vector.
    fn finish(
        self,
        peer_share: &[u8; 32],
        ada: &[u8],
        adb: &[u8],
    ) -> HubResult<Isk> {
        let peer_point = CompressedRistretto(*peer_share)
            .decompress()
            .ok_or(HubError::CryptoFailed("cpace peer point"))?;
        let shared = self.scalar * peer_point;
        if shared.is_identity() {
            return Err(HubError::CryptoFailed("cpace identity shared point"));
        }
        let (ya, yb) = match self.role {
            CpaceRole::Initiator => (&self.share, peer_share),
            CpaceRole::Responder => (peer_share, &self.share),
        };
        let mut input = lv(&[
            b"CPaceRistretto255_ISK",
            &self.sid,
            &shared.compress().to_bytes(),
        ]);
        input.extend(lv(&[ya, ada, yb, adb]));
        Ok(Isk(Zeroizing::new(Sha512::digest(input).into())))
    }
}

// ---------------------------------------------------------------------
// Noise IK / XXpsk3 (02 §6.2, §6.3)
// ---------------------------------------------------------------------

/// Why a handshake `read_message` failed, split finely enough
/// for the host driver: a decrypt failure on PairFinish
/// message 3 means the pairing secret was wrong (`wrongPin`
/// reject + failure counting, 02 §6.2); everything else is
/// `badHandshake`. The [`NoiseHandshake`] trait collapses
/// both to [`HubError::CryptoFailed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseReadError {
    Decrypt,
    Other(&'static str),
}

/// One Noise handshake (IK or XXpsk3). Implements
/// [`NoiseHandshake`]; call [`Self::into_transport`] once
/// [`NoiseHandshake::is_complete`].
pub struct NoiseSession {
    state: snow::HandshakeState,
    pattern: &'static str,
    prologue: &'static str,
}
impl fmt::Debug for NoiseSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoiseSession")
            .field("pattern", &self.pattern)
            .field("prologue", &self.prologue)
            .finish_non_exhaustive()
    }
}

impl NoiseSession {
    /// IK initiator (paired client reconnecting): pins the
    /// host static key. Write message 1 (96 B with empty
    /// payload), read message 2 (48 B), then transport.
    pub fn ik_initiator(
        local_private: &[u8; 32],
        remote_public: &PublicKey32,
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_IK,
            PROLOGUE_CONNECT_IK,
            local_private,
            Some(&remote_public.0),
            true,
            None,
        )
    }

    /// IK responder (host): read message 1, check
    /// [`NoiseHandshake::remote_static`] against the trust
    /// table, only then write message 2.
    pub fn ik_responder(local_private: &[u8; 32]) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_IK,
            PROLOGUE_CONNECT_IK,
            local_private,
            None,
            false,
            None,
        )
    }

    /// XXpsk3 initiator (pairing client). The mode fixes the
    /// prologue; the PSK is set from the CPace ISK before
    /// writing message 3.
    pub fn xxpsk3_initiator(
        local_private: &[u8; 32],
        mode: PairMode,
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_XXPSK3,
            mode.prologue(),
            local_private,
            None,
            true,
            None,
        )
    }

    /// XXpsk3 responder (pairing host). The PSK is set from
    /// the CPace ISK before reading message 3; a decrypt
    /// failure there is the wrong-secret signal.
    pub fn xxpsk3_responder(
        local_private: &[u8; 32],
        mode: PairMode,
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_XXPSK3,
            mode.prologue(),
            local_private,
            None,
            false,
            None,
        )
    }

    fn build(
        pattern: &'static str,
        prologue: &'static str,
        local_private: &[u8; 32],
        remote_public: Option<&[u8; 32]>,
        initiator: bool,
        fixed_ephemeral: Option<&[u8; 32]>,
    ) -> HubResult<Self> {
        let params: snow::params::NoiseParams = pattern
            .parse()
            .map_err(|_| HubError::CryptoFailed("noise params"))?;
        let mut builder = snow::Builder::new(params)
            .local_private_key(local_private)
            .map_err(|_| HubError::CryptoFailed("noise local key"))?
            .prologue(prologue.as_bytes())
            .map_err(|_| HubError::CryptoFailed("noise prologue"))?;
        if let Some(remote) = remote_public {
            builder = builder
                .remote_public_key(remote)
                .map_err(|_| HubError::CryptoFailed("noise remote key"))?;
        }
        if let Some(ephemeral) = fixed_ephemeral {
            builder = builder.fixed_ephemeral_key_for_testing_only(ephemeral);
        }
        let state = if initiator {
            builder.build_initiator()
        } else {
            builder.build_responder()
        }
        .map_err(|_| HubError::CryptoFailed("noise build"))?;
        Ok(Self { state, pattern, prologue })
    }

    /// Mix the CPace ISK (first 32 bytes) in as the XXpsk3
    /// PSK at message 3. Call after message 2, before
    /// writing (initiator) or reading (responder) message 3.
    pub fn set_psk_from_isk(&mut self, isk: &Isk) -> HubResult<()> {
        self.state
            .set_psk(3, &isk.0[..32])
            .map_err(|_| HubError::CryptoFailed("noise set_psk"))
    }

    /// [`NoiseHandshake::read_message`] with the decrypt/other
    /// distinction the pairing driver needs (see
    /// [`NoiseReadError`]).
    pub fn read_message_classified(
        &mut self,
        message: &[u8],
    ) -> Result<Vec<u8>, NoiseReadError> {
        if message.len() > NOISE_MAX_MESSAGE {
            return Err(NoiseReadError::Other("noise message too large"));
        }
        let mut payload = vec![0u8; message.len()];
        let n = self.state.read_message(message, &mut payload).map_err(|e| {
            if e == snow::Error::Decrypt {
                NoiseReadError::Decrypt
            } else {
                NoiseReadError::Other("noise read_message")
            }
        })?;
        payload.truncate(n);
        Ok(payload)
    }

    /// Finish the handshake and take the transport cipher.
    /// Fails unless the handshake is complete; the remote
    /// static key (for trust/fingerprint checks) stays
    /// available on the returned [`NoiseTransport`].
    pub fn into_transport(self) -> HubResult<NoiseTransport> {
        if !self.state.is_handshake_finished() {
            return Err(HubError::InvalidTransition(
                "noise handshake not complete",
            ));
        }
        let remote_static = self.remote_static();
        let state = self
            .state
            .into_transport_mode()
            .map_err(|_| HubError::CryptoFailed("noise transport"))?;
        Ok(NoiseTransport { state, remote_static })
    }

    /// Test-only constructors with a fixed ephemeral key, for
    /// reproducing the upstream channel vectors byte-for-byte.
    /// Never use outside `#[cfg(test)]`: a reused ephemeral
    /// destroys the handshake's forward secrecy.
    #[cfg(test)]
    pub(crate) fn ik_initiator_fixed_ephemeral(
        local_private: &[u8; 32],
        remote_public: &PublicKey32,
        ephemeral: &[u8; 32],
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_IK,
            PROLOGUE_CONNECT_IK,
            local_private,
            Some(&remote_public.0),
            true,
            Some(ephemeral),
        )
    }

    #[cfg(test)]
    pub(crate) fn ik_responder_fixed_ephemeral(
        local_private: &[u8; 32],
        ephemeral: &[u8; 32],
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_IK,
            PROLOGUE_CONNECT_IK,
            local_private,
            None,
            false,
            Some(ephemeral),
        )
    }

    #[cfg(test)]
    pub(crate) fn xxpsk3_initiator_fixed_ephemeral(
        local_private: &[u8; 32],
        mode: PairMode,
        ephemeral: &[u8; 32],
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_XXPSK3,
            mode.prologue(),
            local_private,
            None,
            true,
            Some(ephemeral),
        )
    }

    #[cfg(test)]
    pub(crate) fn xxpsk3_responder_fixed_ephemeral(
        local_private: &[u8; 32],
        mode: PairMode,
        ephemeral: &[u8; 32],
    ) -> HubResult<Self> {
        Self::build(
            NOISE_PATTERN_XXPSK3,
            mode.prologue(),
            local_private,
            None,
            false,
            Some(ephemeral),
        )
    }
}

impl NoiseHandshake for NoiseSession {
    fn pattern(&self) -> &'static str {
        self.pattern
    }
    fn prologue(&self) -> &'static str {
        self.prologue
    }
    fn write_message(&mut self, payload: &[u8]) -> HubResult<Vec<u8>> {
        // Handshake overhead is at most e(32) + encrypted
        // s(32+16) + tag(16); 128 covers every message here.
        if payload.len() + 128 > NOISE_MAX_MESSAGE {
            return Err(HubError::MessageTooLarge(payload.len()));
        }
        let mut message = vec![0u8; payload.len() + 128];
        let n = self
            .state
            .write_message(payload, &mut message)
            .map_err(|_| HubError::CryptoFailed("noise write_message"))?;
        message.truncate(n);
        Ok(message)
    }
    fn read_message(&mut self, message: &[u8]) -> HubResult<Vec<u8>> {
        self.read_message_classified(message)
            .map_err(|_| HubError::CryptoFailed("noise read_message"))
    }
    fn remote_static(&self) -> Option<PublicKey32> {
        self.state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .map(PublicKey32)
    }
    fn is_complete(&self) -> bool {
        self.state.is_handshake_finished()
    }
}

/// Post-handshake transport cipher (ChaCha20-Poly1305, nonce
/// counters internal to snow). One record per `seal`/`open`;
/// records must be opened in order, exactly once — a replay
/// or reorder fails authentication, by design.
pub struct NoiseTransport {
    state: snow::TransportState,
    remote_static: Option<PublicKey32>,
}
impl fmt::Debug for NoiseTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NoiseTransport(<redacted>)")
    }
}

impl NoiseTransport {
    /// Remote static public key learned in the handshake.
    pub fn remote_static(&self) -> Option<PublicKey32> {
        self.remote_static
    }
}

impl TransportCipher for NoiseTransport {
    fn seal(&mut self, plaintext_record: &[u8]) -> HubResult<Vec<u8>> {
        if plaintext_record.len() + 16 > NOISE_MAX_MESSAGE {
            return Err(HubError::MessageTooLarge(plaintext_record.len()));
        }
        let mut ciphertext = vec![0u8; plaintext_record.len() + 16];
        let n = self
            .state
            .write_message(plaintext_record, &mut ciphertext)
            .map_err(|_| HubError::CryptoFailed("noise transport seal"))?;
        ciphertext.truncate(n);
        Ok(ciphertext)
    }
    fn open(&mut self, ciphertext: &[u8]) -> HubResult<Vec<u8>> {
        if ciphertext.len() > NOISE_MAX_MESSAGE {
            return Err(HubError::MessageTooLarge(ciphertext.len()));
        }
        let mut plaintext = vec![0u8; ciphertext.len()];
        let n = self
            .state
            .read_message(ciphertext, &mut plaintext)
            .map_err(|_| HubError::CryptoFailed("noise transport open"))?;
        plaintext.truncate(n);
        Ok(plaintext)
    }
}

// ---------------------------------------------------------------------
// Tests: upstream vectors first, then live round-trips.
// Vector values are from upstream `channel/vectors/
// {channel,cpace-b3}.json` (02 §6); frame kind bytes are
// stripped — this module deals in Noise/CPace bodies only.
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
    fn arr32(s: &str) -> [u8; 32] {
        unhex(s).try_into().unwrap()
    }

    /// draft-irtf-cfrg-cpace-21 appendix B.3 (initiator–
    /// responder, ristretto255 + SHA-512), via upstream
    /// `cpace-b3.json`. CI/AD are binary here, unlike the
    /// runner prologue/empty-AD profile.
    #[test]
    fn cpace_appendix_b3_vector() {
        let prs = unhex("50617373776f7264");
        let ci = unhex("0b415f696e69746961746f720b425f726573706f6e646572");
        let sid = unhex("7e4b4791d6a8ef019b936c79fb7f2c57");
        let ya = arr32(
            "da3d23700a9e5699258aef94dc060dfda5ebb61f02a5ea77fad53f4ff0976d08",
        );
        let yb = arr32(
            "d2316b454718c35362d83d69df6320f38578ed5984651435e2949762d900b80d",
        );
        assert_eq!(
            hex(cpace_generator(&prs, &ci, &sid).compress().as_bytes()),
            "222b6b195fe84b1652badb6f6a3ae3d24341e7306967f0b8115b40d5698c7e56"
        );
        let a = CpaceParty::new(&prs, &ci, &sid, ya, CpaceRole::Initiator)
            .unwrap();
        let b = CpaceParty::new(&prs, &ci, &sid, yb, CpaceRole::Responder)
            .unwrap();
        assert_eq!(
            hex(&a.share),
            "d6bac480f2c386c394efc7c47adb9925dcd2630b64f240c50f8d0eec482b9157"
        );
        assert_eq!(
            hex(&b.share),
            "3ea7e0b19560d7c0b0f5734f63b955286dfa8232b5ebe63324e2d9e7433f7258"
        );
        let (a_share, b_share) = (a.share, b.share);
        let isk_a = a.finish(&b_share, b"ADa", b"ADb").unwrap();
        let isk_b = b.finish(&a_share, b"ADa", b"ADb").unwrap();
        let expected = "b69effbf61b51d56401c0f65601abe428de8206feaaf0e32198896dcae7b35cd2b38950a39dfd5d4a79164614c2984f7daa460b588c1e80c3fa2068af7900447";
        assert_eq!(hex(&*isk_a.0), expected);
        assert_eq!(hex(&*isk_b.0), expected);
        // Invalid peer points from the vector, plus all-0/all-1.
        for point in [
            "2b3c6b8c4f3800e7aef6864025b4ed79bd599117e427c41bd47d93d654b4a51c",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        ] {
            let party =
                CpaceParty::new(&prs, &ci, &sid, ya, CpaceRole::Initiator)
                    .unwrap();
            assert!(party.finish(&arr32(point), b"", b"").is_err(), "{point}");
        }
        // Zero scalar is rejected, not silently used.
        assert!(CpaceParty::new(b"123456", b"", b"", [0; 32],
                                CpaceRole::Initiator)
            .is_err());
    }

    // Upstream channel.json inputs: static/ephemeral/scalar
    // keys are repeated bytes, PIN "012345", sid 0x05×16.
    const CLIENT_STATIC: [u8; 32] = [1; 32];
    const HOST_STATIC: [u8; 32] = [2; 32];
    const CLIENT_EPH: [u8; 32] = [3; 32];
    const HOST_EPH: [u8; 32] = [4; 32];
    const SID: [u8; 16] = [5; 16];
    const CLIENT_SCALAR: [u8; 32] = [6; 32];
    const HOST_SCALAR: [u8; 32] = [7; 32];

    #[test]
    fn static_public_and_fingerprint_vectors() {
        let client = public_from_private(&CLIENT_STATIC);
        let host = public_from_private(&HOST_STATIC);
        assert_eq!(
            hex(&client.0),
            "a4e09292b651c278b9772c569f5fa9bb13d906b46ab68c9df9dc2b4409f8a209"
        );
        assert_eq!(
            hex(&host.0),
            "ce8d3ad1ccb633ec7b70c17814a5c76ecd029685050d344745ba05870e587d59"
        );
        assert_eq!(fingerprint_of(&client).compact_hex(),
                   "1a92f23852dc908d9731");
        assert_eq!(fingerprint_of(&host).compact_hex(),
                   "cfa570c653bd212b10a9");
        // Generated keypairs are self-consistent.
        let generated = generate_static_keypair().unwrap();
        assert_eq!(public_from_private(&generated.private), generated.public);
    }

    /// Full PIN pairing, byte-for-byte against channel.json
    /// `pair` frames (kind byte stripped) and `records`.
    #[test]
    fn channel_pair_vector_byte_exact() {
        let client_cpace = RistrettoCpace::initiator();
        let (client_party, ya) = client_cpace
            .start_with_scalar(b"012345", "runner-pair-v1", &SID,
                               CLIENT_SCALAR)
            .unwrap();
        let mut client = NoiseSession::xxpsk3_initiator_fixed_ephemeral(
            &CLIENT_STATIC, PairMode::Pin, &CLIENT_EPH)
            .unwrap();
        assert_eq!(client.pattern(), NOISE_PATTERN_XXPSK3);
        assert_eq!(client.prologue(), "runner-pair-v1");
        let msg1 = client.write_message(&[]).unwrap();
        assert_eq!(msg1.len(), 48);
        let mut opener = SID.to_vec();
        opener.extend_from_slice(&ya);
        opener.extend_from_slice(&msg1);
        assert_eq!(hex(&opener),
            "05050505050505050505050505050505f06f406c7f5c6941f956009c27d3788f387fa58c64c3ee1f8a5cc2bbfdc67c335dfedd3b6bd47f6fa28ee15d969d5bb0ea53774d488bdaf9df1c6e0124b3ef223d4296f324bbf70f1ad33fba43b30991");

        let host_cpace = RistrettoCpace::responder();
        let (host_party, yb) = host_cpace
            .start_with_scalar(b"012345", "runner-pair-v1", &SID,
                               HOST_SCALAR)
            .unwrap();
        let host_isk = host_cpace.finish(host_party, &ya).unwrap();
        let mut host = NoiseSession::xxpsk3_responder_fixed_ephemeral(
            &HOST_STATIC, PairMode::Pin, &HOST_EPH)
            .unwrap();
        assert_eq!(host.read_message(&msg1).unwrap(), b"");
        let msg2 = host.write_message(&[]).unwrap();
        assert_eq!(msg2.len(), 96);
        let mut reply = yb.to_vec();
        reply.extend_from_slice(&msg2);
        assert_eq!(hex(&reply),
            "680f8a2c74fbbbdced3540d95168a2946c43fd815b41fc92991df358b66e2d59ac01b2209e86354fb853237b5de0f4fab13c7fcbf433a61c019369617fecf10bbf9b5fc689c59c49a5ba82f99bbd09ea850d5dd361c269336bed0833f998c7a2c5948c5ea4382ff1ae1afdf401445be68677d0a8e698ba6a490a7fb3046f3bb5");

        let client_isk = client_cpace.finish(client_party, &yb).unwrap();
        assert_eq!(hex(&*client_isk.0),
            "147bc10b13435b9a6b85ca5a074bee4849d8a712de52e6021bee334f3bde8483d616b6f62c29469e08ccc5b63e7acce493c9cf6e6df5f8aca26cc81c0c5bdd10");
        assert_eq!(&*client_isk.0, &*host_isk.0);
        assert_eq!(client.read_message(&msg2).unwrap(), b"");
        // Host static key is visible (and must be fingerprint-
        // checked) before message 3 is sent.
        assert_eq!(client.remote_static(),
                   Some(public_from_private(&HOST_STATIC)));
        client.set_psk_from_isk(&client_isk).unwrap();
        let msg3 = client
            .write_message(br#"{"name":"Chrome on Windows"}"#)
            .unwrap();
        assert_eq!(hex(&msg3),
            "25cd249d14fcab3aefe0a4da1143c7924b66bb1506daf37971082290f2140b68e0ef99eea0672bfc6e929cc5133c5ba286ec94d0e1dc6401d38750261ee2657bad0258bc553f9de73a15900e0058633d4c0bec376129774e66f0f77a");
        assert!(client.is_complete());

        host.set_psk_from_isk(&host_isk).unwrap();
        assert_eq!(host.read_message_classified(&msg3).unwrap(),
                   br#"{"name":"Chrome on Windows"}"#);
        assert!(host.is_complete());
        assert_eq!(host.remote_static(),
                   Some(public_from_private(&CLIENT_STATIC)));

        // Transport records from the vector: client seals two,
        // host seals one (kind byte stripped from frames).
        let mut client_t = client.into_transport().unwrap();
        let mut host_t = host.into_transport().unwrap();
        assert_eq!(client_t.remote_static(),
                   Some(public_from_private(&HOST_STATIC)));
        assert_eq!(host_t.remote_static(),
                   Some(public_from_private(&CLIENT_STATIC)));
        let record1 = unhex(
            "007b2274797065223a2268656c6c6f222c2276657273696f6e73223a5b315d2c");
        let sealed1 = client_t.seal(&record1).unwrap();
        assert_eq!(hex(&sealed1),
            "70ddd3ccff7071dccb95e51af2b0be706f0f71b92f78eadfb5f87f7df32b9d0e63d5ec01db0760793198d02b466cfe6c");
        assert_eq!(host_t.open(&sealed1).unwrap(), record1);
        let record2 = unhex(
            "0122636c69656e74223a22776562222c226275696c64223a22766563746f72227d");
        let sealed2 = client_t.seal(&record2).unwrap();
        assert_eq!(hex(&sealed2),
            "0a75f6fa83cfbad1ae20b09100aff6c2c7d0df770a87a726d55a808a5f8c2392d2c909db63ee8f602420b3b8a414bff8e8");
        assert_eq!(host_t.open(&sealed2).unwrap(), record2);
        let record3 = unhex(
            "017b2274797065223a2277656c636f6d65222c2276657273696f6e223a312c226e616d65223a224d61632053747564696f222c2272756e6e657256657273696f6e223a22302e31362e37222c22706c6174666f726d223a226d61636f73222c226665617475726573223a5b5d7d");
        let sealed3 = host_t.seal(&record3).unwrap();
        assert_eq!(hex(&sealed3),
            "43984e9d6a9a7424e18037b5d161542cbbeaa3e082365c295651580b974fa34258654995f4952b512b1aa90e780838ba8bad61cf4a0e25bfecc83c506e0ebec443a10c316270be6c253c8c722682355066a8f99105b27f9303481e0554d7727911b681c095b76426f4c9d42657edc726d5c1c4e4cbcf99757d02713d46");
        assert_eq!(client_t.open(&sealed3).unwrap(), record3);
    }

    /// IK reconnect, byte-for-byte against channel.json
    /// `connect` frames (kind byte stripped).
    #[test]
    fn channel_ik_vector_byte_exact() {
        let host_public = public_from_private(&HOST_STATIC);
        let mut client = NoiseSession::ik_initiator_fixed_ephemeral(
            &CLIENT_STATIC, &host_public, &CLIENT_EPH)
            .unwrap();
        assert_eq!(client.pattern(), NOISE_PATTERN_IK);
        assert_eq!(client.prologue(), PROLOGUE_CONNECT_IK);
        let msg1 = client.write_message(&[]).unwrap();
        assert_eq!(msg1.len(), 96);
        assert_eq!(hex(&msg1),
            "5dfedd3b6bd47f6fa28ee15d969d5bb0ea53774d488bdaf9df1c6e0124b3ef22d5ea48b87c259312e4124f5b8ab09dbabfeeac5b1a722c5a59f272aaf504600661f1d19b5373a91c2b85343de97068f91496fc64f213dbfc3cd27bdc36d1030d");

        let mut host = NoiseSession::ik_responder_fixed_ephemeral(
            &HOST_STATIC, &HOST_EPH)
            .unwrap();
        assert_eq!(host.read_message(&msg1).unwrap(), b"");
        // Responder learns the client static key from msg1 —
        // the trust-table check happens here, before msg2.
        assert_eq!(host.remote_static(),
                   Some(public_from_private(&CLIENT_STATIC)));
        let msg2 = host.write_message(&[]).unwrap();
        assert_eq!(msg2.len(), 48);
        assert_eq!(hex(&msg2),
            "ac01b2209e86354fb853237b5de0f4fab13c7fcbf433a61c019369617fecf10b97e799609a8667ffc79064480c4176df");
        assert!(host.is_complete());
        assert_eq!(client.read_message(&msg2).unwrap(), b"");
        assert!(client.is_complete());
        assert_eq!(client.remote_static(), Some(host_public));

        let mut client_t = client.into_transport().unwrap();
        let mut host_t = host.into_transport().unwrap();
        let sealed = client_t.seal(b"ping").unwrap();
        assert_eq!(host_t.open(&sealed).unwrap(), b"ping");
        let sealed = host_t.seal(b"pong").unwrap();
        assert_eq!(client_t.open(&sealed).unwrap(), b"pong");
    }

    /// Live pairing with generated keys and OS randomness,
    /// both modes; then IK reconnect with the paired keys.
    #[test]
    fn live_pair_then_ik_roundtrip() {
        for mode in [PairMode::Pin, PairMode::Link] {
            let secret: &[u8] = match mode {
                PairMode::Pin => b"012345",
                PairMode::Link => b"link-secret-string",
            };
            let client_key = generate_static_keypair().unwrap();
            let host_key = generate_static_keypair().unwrap();
            let sid = random_sid().unwrap();

            let client_cpace = RistrettoCpace::initiator();
            let (client_party, ya) = client_cpace
                .start(secret, mode.prologue(), &sid)
                .unwrap();
            let mut client =
                NoiseSession::xxpsk3_initiator(&client_key.private, mode)
                    .unwrap();
            let msg1 = client.write_message(&[]).unwrap();

            let host_cpace = RistrettoCpace::responder();
            let (host_party, yb) = host_cpace
                .start(secret, mode.prologue(), &sid)
                .unwrap();
            let host_isk = host_cpace.finish(host_party, &ya).unwrap();
            let mut host =
                NoiseSession::xxpsk3_responder(&host_key.private, mode)
                    .unwrap();
            host.read_message(&msg1).unwrap();
            let msg2 = host.write_message(&[]).unwrap();

            let client_isk = client_cpace.finish(client_party, &yb).unwrap();
            client.read_message(&msg2).unwrap();
            assert_eq!(client.remote_static(), Some(host_key.public));
            client.set_psk_from_isk(&client_isk).unwrap();
            let msg3 = client.write_message(br#"{"name":"qt"}"#).unwrap();
            host.set_psk_from_isk(&host_isk).unwrap();
            assert_eq!(host.read_message_classified(&msg3).unwrap(),
                       br#"{"name":"qt"}"#);
            assert_eq!(host.remote_static(), Some(client_key.public));
            let mut client_t = client.into_transport().unwrap();
            let mut host_t = host.into_transport().unwrap();
            let sealed = client_t.seal(b"hello").unwrap();
            assert_eq!(host_t.open(&sealed).unwrap(), b"hello");

            // IK reconnect with the now-paired keys.
            let mut client = NoiseSession::ik_initiator(
                &client_key.private, &host_key.public)
                .unwrap();
            let msg1 = client.write_message(&[]).unwrap();
            let mut host =
                NoiseSession::ik_responder(&host_key.private).unwrap();
            host.read_message(&msg1).unwrap();
            assert_eq!(host.remote_static(), Some(client_key.public));
            let msg2 = host.write_message(&[]).unwrap();
            client.read_message(&msg2).unwrap();
            let mut client_t = client.into_transport().unwrap();
            let mut host_t = host.into_transport().unwrap();
            let sealed = host_t.seal(b"welcome").unwrap();
            assert_eq!(client_t.open(&sealed).unwrap(), b"welcome");
            // Tampered ciphertext fails authentication.
            let mut bad = client_t.seal(b"x").unwrap();
            bad[0] ^= 1;
            assert!(host_t.open(&bad).is_err());
        }
    }

    /// Wrong pairing secret: CPace completes (it always does)
    /// but message 3 fails to decrypt on the host — the
    /// `wrongPin` signal. Cross-mode (PIN vs Link prologue)
    /// fails even earlier, at message 2.
    #[test]
    fn wrong_secret_and_cross_mode_fail() {
        let client_key = generate_static_keypair().unwrap();
        let host_key = generate_static_keypair().unwrap();
        let sid = random_sid().unwrap();

        let client_cpace = RistrettoCpace::initiator();
        let (client_party, ya) = client_cpace
            .start(b"999999", PairMode::Pin.prologue(), &sid)
            .unwrap();
        let mut client = NoiseSession::xxpsk3_initiator(
            &client_key.private, PairMode::Pin)
            .unwrap();
        let msg1 = client.write_message(&[]).unwrap();

        let host_cpace = RistrettoCpace::responder();
        let (host_party, yb) = host_cpace
            .start(b"012345", PairMode::Pin.prologue(), &sid)
            .unwrap();
        let host_isk = host_cpace.finish(host_party, &ya).unwrap();
        let mut host = NoiseSession::xxpsk3_responder(
            &host_key.private, PairMode::Pin)
            .unwrap();
        host.read_message(&msg1).unwrap();
        let msg2 = host.write_message(&[]).unwrap();

        let client_isk = client_cpace.finish(client_party, &yb).unwrap();
        assert_ne!(&*client_isk.0, &*host_isk.0);
        client.read_message(&msg2).unwrap();
        client.set_psk_from_isk(&client_isk).unwrap();
        let msg3 = client.write_message(br#"{"name":"qt"}"#).unwrap();
        host.set_psk_from_isk(&host_isk).unwrap();
        assert_eq!(host.read_message_classified(&msg3),
                   Err(NoiseReadError::Decrypt));

        // Cross-mode: Link client against PIN host must not
        // get past message 2 (prologue domain separation).
        let sid = random_sid().unwrap();
        let (client_party, ya) = client_cpace
            .start(b"012345", PairMode::Link.prologue(), &sid)
            .unwrap();
        let mut client = NoiseSession::xxpsk3_initiator(
            &client_key.private, PairMode::Link)
            .unwrap();
        let msg1 = client.write_message(&[]).unwrap();
        let (host_party, yb) = host_cpace
            .start(b"012345", PairMode::Pin.prologue(), &sid)
            .unwrap();
        let _host_isk = host_cpace.finish(host_party, &ya).unwrap();
        let mut host = NoiseSession::xxpsk3_responder(
            &host_key.private, PairMode::Pin)
            .unwrap();
        // Host may or may not accept msg1 (it is only `e`);
        // the client must reject msg2 either way.
        if host.read_message(&msg1).is_ok() {
            let msg2 = host.write_message(&[]).unwrap();
            let _client_isk =
                client_cpace.finish(client_party, &yb).unwrap();
            assert!(client.read_message(&msg2).is_err());
        }
    }

    /// IK against a wrong pinned host key / wrong client key
    /// fails closed; transport before completion is refused.
    #[test]
    fn ik_wrong_keys_fail_closed() {
        let client_key = generate_static_keypair().unwrap();
        let host_key = generate_static_keypair().unwrap();
        let other_key = generate_static_keypair().unwrap();

        // Client pins the wrong host key: host cannot read
        // message 1 (es/ss against a different static key).
        let mut client = NoiseSession::ik_initiator(
            &client_key.private, &other_key.public)
            .unwrap();
        assert!(!client.is_complete());
        let msg1 = client.write_message(&[]).unwrap();
        let mut host = NoiseSession::ik_responder(&host_key.private).unwrap();
        assert!(host.read_message(&msg1).is_err());
        assert!(host.into_transport().is_err());
    }
}
