//! Stateless symmetric AEAD TURN session tickets and `Secp256k1MlKem768` credential derivation.
//!
//! Basis: `(TurnTicketSubject, TurnTicketClaims, StatelessTurnTicket, TurnTicketKeyring)`
//! Span: Covers RFC 5389 STUN `USERNAME` (`<= 512 B`) and `MESSAGE-INTEGRITY` password derivation
//! across unlinkable anonymous reservations, authenticated reservations, and session/account
//! leases without storing a per-client password table on the TURN server.
//! Minimality: Every primitive passes the Knock-Out Test:
//! - `AnonymousReservation` covers unlinkable `turn.ticket` onion invocations with single-use replay protection.
//! - `PrincipalReservation` covers DID-allowlisted single-use reservations.
//! - `PrincipalLease` covers multi-connection WebRTC ICE transport credentials bounded by delegation or account lifetime.
//!
//! Tightness: `TurnTicketClaims::decode_bytes` rejects unknown subject tags and non-zero DID bytes on
//! `AnonymousReservation`; `StatelessTurnTicket` validates exact `90`-byte sealed length on construction.
//!
//! Law: `forall k claims, keyring.open(&keyring.seal(&claims)?) == Ok(claims)`, and
//! `forall ticket, ticket.to_stun_username()?.len() <= MAX_STUN_USERNAME_BYTES`.

mod authority;
mod url;

#[cfg(test)]
mod tests;

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

pub use authority::generate_kem_secret_key;
pub use authority::pack_turn_ticket_auth;
pub use authority::IssuedTurnTicket;
pub use authority::PendingTurnKemClient;
pub use authority::TurnClientProof;
pub use authority::TurnClientSigner;
pub use authority::TurnTicketAuthority;
pub use authority::TurnTicketControlRequest;
pub use authority::TurnTicketIntent;
pub use authority::TurnTicketMinter;
use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use hkdf::Hkdf;
use rand::RngCore;
use rings_core::dht::Did;
use rings_core::error::Error;
use rings_core::error::Result;
use rings_core::utils::SystemEntropy;
use serde::Deserialize;
use serde::Serialize;
use sha2::Sha256;
pub use url::decode_turn_kem_pubkey;
pub use url::encode_turn_kem_pubkey;
pub use url::extract_turn_server_kem_pubkey;
pub use url::format_turn_server_url;
pub use url::has_legacy_turn_pubkey_query_param;
pub use url::has_turn_kem_query_param;
use zeroize::Zeroizing;

/// Maximum byte length of a STUN `USERNAME` attribute under RFC 5389 Section 15.3 (`< 513` bytes).
pub const MAX_STUN_USERNAME_BYTES: usize = 512;

/// Domain separator for control-plane `Secp256k1MlKem768` TURN encapsulation (#1403).
pub const TURN_KEM_DOMAIN: &[u8] = b"rings-turn:kem-v2";

/// `HKDF-SHA256` `info` label for deriving the 16-byte TURN `MESSAGE-INTEGRITY` secret (#1403).
pub const TURN_CREDENTIAL_KDF_INFO: &[u8] = b"rings-turn-credential-v2";

/// Domain separator for control-plane client authentication signatures (#1403).
pub const TURN_TICKET_AUTH_DOMAIN: &str = "rings-turn-ticket-auth-v2";

/// Prefix applied to Base58-encoded [`StatelessTurnTicket`] strings in STUN `USERNAME`.
pub const TURN_TICKET_USERNAME_PREFIX: &str = "tkt-";

/// Exact byte length of an unencrypted [`TurnTicketClaims`] payload (`1 + 16 + 20 + 16 + 8 = 61`).
pub const STATELESS_TURN_TICKET_PLAINTEXT_BYTES: usize = 61;

/// Exact byte length of a sealed [`StatelessTurnTicket`] (`1 B key_id + 12 B nonce + 61 B ct + 16 B tag = 90`).
pub const STATELESS_TURN_TICKET_BYTES: usize = 1 + 12 + STATELESS_TURN_TICKET_PLAINTEXT_BYTES + 16;

/// Symmetric AEAD key byte length for [`TurnTicketKeyring`] (`ChaCha20-Poly1305`, 256-bit).
pub const TURN_TICKET_KEY_BYTES: usize = 32;

/// Additional authenticated data prefix binding `key_id` and protocol version to every sealed ticket.
const TURN_STATELESS_TICKET_AAD_PREFIX: &[u8] = b"rings-turn:stateless-ticket:v2\0";

/// Subject tag byte for [`TurnTicketSubject::AnonymousReservation`].
const SUBJECT_TAG_ANONYMOUS_RESERVATION: u8 = 0x00;
/// Subject tag byte for [`TurnTicketSubject::PrincipalReservation`].
const SUBJECT_TAG_PRINCIPAL_RESERVATION: u8 = 0x01;
/// Subject tag byte for [`TurnTicketSubject::PrincipalLease`].
const SUBJECT_TAG_PRINCIPAL_LEASE: u8 = 0x02;

/// Derive the 16-byte secret material backing [`TurnCredentials::credential`] from `ss_turn` and
/// `credential_seed` via `HKDF-SHA256`.
pub fn derive_turn_credential_secret(
    ss_turn: &[u8; 32],
    credential_seed: &[u8; 16],
) -> Result<Zeroizing<[u8; 16]>> {
    let hk = Hkdf::<Sha256>::new(Some(credential_seed), ss_turn);
    let mut secret = Zeroizing::new([0u8; 16]);
    hk.expand(TURN_CREDENTIAL_KDF_INFO, secret.as_mut_slice())
        .map_err(|_| Error::Encode)?;
    Ok(secret)
}

/// Encode a 16-byte TURN credential secret as a Base58 password string for RFC 5389 `MESSAGE-INTEGRITY`.
pub fn encode_turn_credential_secret(secret: &[u8; 16]) -> Result<String> {
    base58_monero::encode(secret).map_err(|_| Error::Encode)
}

/// Subject and single-use reservation policy sealed inside a [`StatelessTurnTicket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnTicketSubject {
    /// Unlinkable anonymous reservation (`turn.ticket` onion invoke); consumes `session_id` once on `Allocate`.
    AnonymousReservation,
    /// Authenticated principal reservation; enforces `TurnAdmissionPolicy` on `Did` and consumes `session_id` once.
    PrincipalReservation(Did),
    /// Authenticated principal lease; enforces `TurnAdmissionPolicy` on `Did` across allocations until `expires_at_ms`.
    PrincipalLease(Did),
}

impl TurnTicketSubject {
    /// Return the authenticated principal [`Did`], or `None` for an unlinkable anonymous ticket.
    pub const fn did(self) -> Option<Did> {
        match self {
            Self::AnonymousReservation => None,
            Self::PrincipalReservation(did) | Self::PrincipalLease(did) => Some(did),
        }
    }

    /// Return `true` when `Allocate` must consume a single-use reservation entry in `TurnAllocationCore`.
    pub const fn requires_reservation(self) -> bool {
        match self {
            Self::AnonymousReservation | Self::PrincipalReservation(_) => true,
            Self::PrincipalLease(_) => false,
        }
    }

    /// Return `true` when this subject represents an unlinkable anonymous reservation.
    pub const fn is_anonymous(self) -> bool {
        matches!(self, Self::AnonymousReservation)
    }

    /// Encode this subject into `(tag_byte, did_bytes)`.
    fn to_wire_parts(self) -> (u8, [u8; 20]) {
        match self {
            Self::AnonymousReservation => (SUBJECT_TAG_ANONYMOUS_RESERVATION, [0u8; 20]),
            Self::PrincipalReservation(did) => {
                (SUBJECT_TAG_PRINCIPAL_RESERVATION, *did.as_fixed_bytes())
            }
            Self::PrincipalLease(did) => (SUBJECT_TAG_PRINCIPAL_LEASE, *did.as_fixed_bytes()),
        }
    }

    /// Decode `(tag_byte, did_bytes)` enforcing canonical zero bytes on `AnonymousReservation`.
    fn from_wire_parts(tag: u8, did_bytes: [u8; 20]) -> Result<Self> {
        match tag {
            SUBJECT_TAG_ANONYMOUS_RESERVATION => {
                if did_bytes != [0u8; 20] {
                    return Err(Error::Decode);
                }
                Ok(Self::AnonymousReservation)
            }
            SUBJECT_TAG_PRINCIPAL_RESERVATION => Ok(Self::PrincipalReservation(Did::from(
                rings_core::ecc::PublicKeyAddress::from(did_bytes),
            ))),
            SUBJECT_TAG_PRINCIPAL_LEASE => Ok(Self::PrincipalLease(Did::from(
                rings_core::ecc::PublicKeyAddress::from(did_bytes),
            ))),
            _ => Err(Error::Decode),
        }
    }
}

/// Authenticated plaintext claims sealed inside a [`StatelessTurnTicket`].
#[derive(Clone, PartialEq, Eq)]
pub struct TurnTicketClaims {
    /// 16-byte random session identifier binding single-use reservations in `TurnAllocationCore`.
    pub session_id: [u8; 16],
    /// Ticket subject and single-use vs lease semantics.
    pub subject: TurnTicketSubject,
    /// 16-byte secret material backing the client's RFC 5389 `MESSAGE-INTEGRITY` password.
    pub credential_secret: Zeroizing<[u8; 16]>,
    /// Ticket expiration timestamp in Unix epoch milliseconds.
    pub expires_at_ms: u64,
}

impl std::fmt::Debug for TurnTicketClaims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnTicketClaims")
            .field("session_id", &self.session_id)
            .field("subject", &self.subject)
            .field("credential_secret", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl TurnTicketClaims {
    /// Return whether this ticket has expired at `now_ms`.
    pub const fn is_expired_at(&self, now_ms: u128) -> bool {
        now_ms > self.expires_at_ms as u128
    }

    /// Encode into the canonical `61`-byte plaintext layout.
    pub fn encode_bytes(&self) -> Zeroizing<[u8; STATELESS_TURN_TICKET_PLAINTEXT_BYTES]> {
        let mut out = Zeroizing::new([0u8; STATELESS_TURN_TICKET_PLAINTEXT_BYTES]);
        let (tag, did_bytes) = self.subject.to_wire_parts();
        if let Some(slot) = out.get_mut(0) {
            *slot = tag;
        }
        if let Some(slot) = out.get_mut(1..17) {
            slot.copy_from_slice(&self.session_id);
        }
        if let Some(slot) = out.get_mut(17..37) {
            slot.copy_from_slice(&did_bytes);
        }
        if let Some(slot) = out.get_mut(37..53) {
            slot.copy_from_slice(self.credential_secret.as_slice());
        }
        if let Some(slot) = out.get_mut(53..61) {
            slot.copy_from_slice(&self.expires_at_ms.to_be_bytes());
        }
        out
    }

    /// Decode from the canonical `61`-byte plaintext layout.
    pub fn decode_bytes(raw: &[u8]) -> Result<Self> {
        if raw.len() != STATELESS_TURN_TICKET_PLAINTEXT_BYTES {
            return Err(Error::Decode);
        }
        let tag = *raw.first().ok_or(Error::Decode)?;
        let mut session_id = [0u8; 16];
        session_id.copy_from_slice(raw.get(1..17).ok_or(Error::Decode)?);
        let mut did_bytes = [0u8; 20];
        did_bytes.copy_from_slice(raw.get(17..37).ok_or(Error::Decode)?);
        let subject = TurnTicketSubject::from_wire_parts(tag, did_bytes)?;
        let mut credential_secret = Zeroizing::new([0u8; 16]);
        credential_secret.copy_from_slice(raw.get(37..53).ok_or(Error::Decode)?);
        let mut exp_bytes = [0u8; 8];
        exp_bytes.copy_from_slice(raw.get(53..61).ok_or(Error::Decode)?);
        let expires_at_ms = u64::from_be_bytes(exp_bytes);
        Ok(Self {
            session_id,
            subject,
            credential_secret,
            expires_at_ms,
        })
    }
}

/// Serde mirror for [`StatelessTurnTicket`] preserving a named container in `serde_reflection`
/// while validating exact `90`-byte sealed length on deserialization.
#[derive(Serialize, Deserialize)]
#[serde(rename = "StatelessTurnTicket")]
struct WireStatelessTurnTicket {
    /// Sealed `90`-byte AEAD envelope (`key_id || nonce || ciphertext || tag`).
    sealed: Vec<u8>,
}

/// Compact `90`-byte server-sealed `ChaCha20-Poly1305` AEAD TURN session ticket (#1403).
///
/// Encodes as `tkt-<base58(sealed)>` (~127 bytes `<= 512` `MAX_STUN_USERNAME_BYTES`) in STUN
/// `USERNAME`, enabling $O(1)$ symmetric server verification with zero per-client password state
/// and zero public-key operations on UDP/TCP STUN packets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WireStatelessTurnTicket", into = "WireStatelessTurnTicket")]
pub struct StatelessTurnTicket(Box<[u8; STATELESS_TURN_TICKET_BYTES]>);

impl TryFrom<WireStatelessTurnTicket> for StatelessTurnTicket {
    type Error = Error;

    fn try_from(raw: WireStatelessTurnTicket) -> Result<Self> {
        Self::from_bytes(&raw.sealed)
    }
}

impl From<StatelessTurnTicket> for WireStatelessTurnTicket {
    fn from(ticket: StatelessTurnTicket) -> Self {
        Self {
            sealed: ticket.0.to_vec(),
        }
    }
}

impl StatelessTurnTicket {
    /// Construct a [`StatelessTurnTicket`] from its exact `90`-byte sealed representation.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != STATELESS_TURN_TICKET_BYTES {
            return Err(Error::Decode);
        }
        let boxed_slice: Box<[u8]> = bytes.to_vec().into_boxed_slice();
        let boxed_arr: Box<[u8; STATELESS_TURN_TICKET_BYTES]> =
            boxed_slice.try_into().map_err(|_| Error::Decode)?;
        Ok(Self(boxed_arr))
    }

    /// Borrow the `90` sealed ticket bytes.
    pub fn as_bytes(&self) -> &[u8; STATELESS_TURN_TICKET_BYTES] {
        &self.0
    }

    /// Return the 1-byte symmetric `key_id` header identifying the sealing key in [`TurnTicketKeyring`].
    pub fn key_id(&self) -> u8 {
        self.0.first().copied().unwrap_or(0)
    }

    /// Encode this sealed ticket as an RFC 5389-compliant STUN `USERNAME` (`tkt-<base58>`).
    pub fn to_stun_username(&self) -> Result<String> {
        let encoded = base58_monero::encode(self.0.as_slice()).map_err(|_| Error::Encode)?;
        let username = format!("{TURN_TICKET_USERNAME_PREFIX}{encoded}");
        if username.len() > MAX_STUN_USERNAME_BYTES {
            return Err(Error::Encode);
        }
        Ok(username)
    }

    /// Decode a [`StatelessTurnTicket`] from an RFC 5389 STUN `USERNAME` (`tkt-<base58>`).
    pub fn from_stun_username(username: &str) -> Result<Self> {
        if username.len() > MAX_STUN_USERNAME_BYTES {
            return Err(Error::Decode);
        }
        let b58_body = username
            .strip_prefix(TURN_TICKET_USERNAME_PREFIX)
            .ok_or(Error::Decode)?;
        if b58_body.is_empty() {
            return Err(Error::Decode);
        }
        let bytes = base58_monero::decode(b58_body).map_err(|_| Error::Decode)?;
        Self::from_bytes(&bytes)
    }
}

/// Build the domain-separated AEAD additional authenticated data binding `key_id`.
fn ticket_aad_for_key_id(key_id: u8) -> [u8; TURN_STATELESS_TICKET_AAD_PREFIX.len() + 1] {
    let mut aad = [0u8; TURN_STATELESS_TICKET_AAD_PREFIX.len() + 1];
    if let Some(prefix) = aad.get_mut(..TURN_STATELESS_TICKET_AAD_PREFIX.len()) {
        prefix.copy_from_slice(TURN_STATELESS_TICKET_AAD_PREFIX);
    }
    if let Some(last) = aad.last_mut() {
        *last = key_id;
    }
    aad
}

/// Rotating symmetric `ChaCha20-Poly1305` keyring for sealing and opening [`StatelessTurnTicket`]s.
///
/// Cloning a keyring shares its monotonic per-key `seal_counter` across clones so concurrent seals
/// under the same in-process key never reuse a counter value; calling [`Self::rotate`] installs a
/// fresh counter for the new `active_key`.
#[derive(Clone)]
pub struct TurnTicketKeyring {
    /// Identifier of the active sealing key.
    active_key_id: u8,
    /// Active 256-bit `ChaCha20-Poly1305` key used for sealing new tickets and opening current ones.
    active_key: Zeroizing<[u8; TURN_TICKET_KEY_BYTES]>,
    /// Optional previous `(key_id, key)` retained across rotation so recently minted tickets open cleanly.
    previous_key: Option<(u8, Zeroizing<[u8; TURN_TICKET_KEY_BYTES]>)>,
    /// Monotonic counter XORed into the trailing 64 bits of each 96-bit AEAD nonce.
    seal_counter: Arc<AtomicU64>,
}

impl std::fmt::Debug for TurnTicketKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnTicketKeyring")
            .field("active_key_id", &self.active_key_id)
            .field("active_key", &"<redacted>")
            .field(
                "previous_key_id",
                &self.previous_key.as_ref().map(|(id, _)| *id),
            )
            .finish()
    }
}

impl Default for TurnTicketKeyring {
    fn default() -> Self {
        Self::random()
    }
}

impl TurnTicketKeyring {
    /// Generate a fresh [`TurnTicketKeyring`] (`active_key_id = 0`) using [`SystemEntropy`].
    pub fn random() -> Self {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Generate a fresh [`TurnTicketKeyring`] (`active_key_id = 0`) from `rng`.
    pub fn random_with_rng(rng: &mut impl RngCore) -> Self {
        let mut key = Zeroizing::new([0u8; TURN_TICKET_KEY_BYTES]);
        rng.fill_bytes(key.as_mut_slice());
        Self {
            active_key_id: 0,
            active_key: key,
            previous_key: None,
            seal_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Construct a [`TurnTicketKeyring`] from an explicit `(key_id, key)`.
    pub fn from_active_key(key_id: u8, key: [u8; TURN_TICKET_KEY_BYTES]) -> Self {
        Self {
            active_key_id: key_id,
            active_key: Zeroizing::new(key),
            previous_key: None,
            seal_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Parse a 32-byte hex-encoded symmetric key (with optional `0x` prefix) under `key_id`.
    pub fn from_hex_key(key_id: u8, hex_str: &str) -> Result<Self> {
        let trimmed = hex_str
            .trim()
            .strip_prefix("0x")
            .or_else(|| hex_str.trim().strip_prefix("0X"))
            .unwrap_or_else(|| hex_str.trim());
        let raw = Zeroizing::new(hex::decode(trimmed).map_err(|_| Error::PrivateKeyBadFormat)?);
        if raw.len() != TURN_TICKET_KEY_BYTES {
            return Err(Error::PrivateKeyBadFormat);
        }
        let mut key = Zeroizing::new([0u8; TURN_TICKET_KEY_BYTES]);
        key.copy_from_slice(&raw);
        Ok(Self {
            active_key_id: key_id,
            active_key: key,
            previous_key: None,
            seal_counter: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Return the active `key_id`.
    pub const fn active_key_id(&self) -> u8 {
        self.active_key_id
    }

    /// Rotate the active sealing key to `(next_key_id, next_key)`, retaining the prior active key
    /// in `previous_key` so in-flight tickets continue to verify until expiry.
    pub fn rotate(&mut self, next_key_id: u8, next_key: [u8; TURN_TICKET_KEY_BYTES]) -> Result<()> {
        if next_key_id == self.active_key_id {
            return Err(Error::InvalidMessage(
                "rotated TURN ticket key_id must differ from current active_key_id".to_string(),
            ));
        }
        let prev = std::mem::replace(&mut self.active_key, Zeroizing::new(next_key));
        let prev_id = self.active_key_id;
        self.active_key_id = next_key_id;
        self.previous_key = Some((prev_id, prev));
        self.seal_counter = Arc::new(AtomicU64::new(0));
        Ok(())
    }

    /// Seal `claims` under the active symmetric key using `rng` mixed with a monotonic 64-bit
    /// counter for the 96-bit AEAD nonce.
    pub fn seal_with_rng(
        &self,
        claims: &TurnTicketClaims,
        rng: &mut impl RngCore,
    ) -> Result<StatelessTurnTicket> {
        let mut nonce_bytes = [0u8; 12];
        rng.fill_bytes(&mut nonce_bytes);
        let seq = self.seal_counter.fetch_add(1, Ordering::Relaxed);
        if let Some(tail) = nonce_bytes.get_mut(4..12) {
            for (dst, src) in tail.iter_mut().zip(seq.to_be_bytes()) {
                *dst ^= src;
            }
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.active_key.as_slice()));
        let plaintext = claims.encode_bytes();
        let aad = ticket_aad_for_key_id(self.active_key_id);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), Payload {
                msg: plaintext.as_slice(),
                aad: &aad,
            })
            .map_err(|_| Error::Encode)?;

        let mut sealed = Box::new([0u8; STATELESS_TURN_TICKET_BYTES]);
        if let Some(slot) = sealed.get_mut(0) {
            *slot = self.active_key_id;
        }
        if let Some(slot) = sealed.get_mut(1..13) {
            slot.copy_from_slice(&nonce_bytes);
        }
        let Some(body_slot) = sealed.get_mut(13..STATELESS_TURN_TICKET_BYTES) else {
            return Err(Error::Encode);
        };
        if ciphertext.len() != body_slot.len() {
            return Err(Error::Encode);
        }
        body_slot.copy_from_slice(&ciphertext);
        Ok(StatelessTurnTicket(sealed))
    }

    /// Seal `claims` under the active symmetric key using [`SystemEntropy`].
    pub fn seal(&self, claims: &TurnTicketClaims) -> Result<StatelessTurnTicket> {
        self.seal_with_rng(claims, &mut SystemEntropy)
    }

    /// Open and authenticate a [`StatelessTurnTicket`] in $O(1)$ symmetric CPU time.
    pub fn open(&self, ticket: &StatelessTurnTicket) -> Result<TurnTicketClaims> {
        let raw = ticket.as_bytes();
        let key_id = *raw.first().ok_or(Error::Decode)?;
        let key_bytes = if key_id == self.active_key_id {
            self.active_key.as_slice()
        } else if let Some((prev_id, ref prev_key)) = self.previous_key {
            if key_id == prev_id {
                prev_key.as_slice()
            } else {
                return Err(Error::VerifySignatureFailed);
            }
        } else {
            return Err(Error::VerifySignatureFailed);
        };

        let nonce_slice = raw.get(1..13).ok_or(Error::Decode)?;
        let ct_slice = raw
            .get(13..STATELESS_TURN_TICKET_BYTES)
            .ok_or(Error::Decode)?;
        let aad = ticket_aad_for_key_id(key_id);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(key_bytes));
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(Nonce::from_slice(nonce_slice), Payload {
                    msg: ct_slice,
                    aad: &aad,
                })
                .map_err(|_| Error::VerifySignatureFailed)?,
        );
        TurnTicketClaims::decode_bytes(&plaintext)
    }

    /// Directly mint a [`StatelessTurnTicket`] and ready-to-use [`TurnCredentials`] for `subject`
    /// using `rng` (intended for TURN operators pre-issuing bootstrap credentials).
    pub fn mint_credentials_with_rng(
        &self,
        subject: TurnTicketSubject,
        expires_at_ms: u64,
        rng: &mut impl RngCore,
    ) -> Result<(StatelessTurnTicket, TurnCredentials)> {
        let mut session_id = [0u8; 16];
        rng.fill_bytes(&mut session_id);
        let mut credential_secret = Zeroizing::new([0u8; 16]);
        rng.fill_bytes(credential_secret.as_mut_slice());
        let credential = encode_turn_credential_secret(&credential_secret)?;
        let claims = TurnTicketClaims {
            session_id,
            subject,
            credential_secret,
            expires_at_ms,
        };
        let ticket = self.seal_with_rng(&claims, rng)?;
        let username = ticket.to_stun_username()?;
        Ok((ticket, TurnCredentials {
            username,
            credential,
        }))
    }

    /// Directly mint a [`StatelessTurnTicket`] and ready-to-use [`TurnCredentials`] for `subject`
    /// using [`SystemEntropy`].
    pub fn mint_credentials(
        &self,
        subject: TurnTicketSubject,
        expires_at_ms: u64,
    ) -> Result<(StatelessTurnTicket, TurnCredentials)> {
        self.mint_credentials_with_rng(subject, expires_at_ms, &mut SystemEntropy)
    }
}

/// RFC 5389 / RFC 5766 TURN long-term credentials backed by a [`StatelessTurnTicket`] (`<= 512 B`
/// `USERNAME`) and a `Secp256k1MlKem768`-derived `MESSAGE-INTEGRITY` password (#1403).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCredentials {
    /// STUN/TURN `USERNAME` attribute carrying `tkt-<base58(sealed_ticket)>` (`<= 512` bytes).
    pub username: String,
    /// STUN/TURN password (`credential`) derived via `HKDF-SHA256(ss_turn, credential_seed, ...)`.
    pub credential: String,
}

impl std::fmt::Debug for TurnCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnCredentials")
            .field("username", &self.username)
            .field("credential", &"<redacted>")
            .finish()
    }
}

impl TurnCredentials {
    /// Format this credential pair into a `turn://`, `turns://`, `turn:`, or `turns:` server URL
    /// when the URL carries no explicit `username:password`, stripping any `?kem=...` parameter.
    pub fn apply_to_ice_server_url(&self, raw_url: &str) -> String {
        url::apply_credentials_to_ice_server_url(self, raw_url)
    }

    /// Apply these TURN credentials to every bare `turn://` or `turns://` entry in a
    /// `;`-separated ICE server configuration string.
    pub fn apply_to_ice_servers(&self, ice_servers: &str) -> String {
        let trimmed = ice_servers.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        trimmed
            .split(';')
            .map(|entry| self.apply_to_ice_server_url(entry))
            .collect::<Vec<_>>()
            .join(";")
    }
}

/// Verified TURN authentication opened symmetrically from a [`StatelessTurnTicket`] STUN `USERNAME`.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedTurnAuth {
    /// 16-byte ticket session identifier.
    pub session_id: [u8; 16],
    /// Authenticated subject and reservation/lease mode.
    pub subject: TurnTicketSubject,
    /// Ticket expiration timestamp in Unix epoch milliseconds.
    pub expires_at_ms: u64,
    /// Symmetric ticket-backed RFC 5389 `MESSAGE-INTEGRITY` password.
    pub credential: String,
}

impl std::fmt::Debug for VerifiedTurnAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedTurnAuth")
            .field("session_id", &self.session_id)
            .field("subject", &self.subject)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("credential", &"<redacted>")
            .finish()
    }
}

impl VerifiedTurnAuth {
    /// Return the authenticated principal [`Did`], or `None` for an anonymous reservation ticket.
    pub const fn did(&self) -> Option<Did> {
        self.subject.did()
    }

    /// Return `Some(session_id)` when `Allocate` must consume a single-use reservation slot in
    /// `TurnAllocationCore`, or `None` for a multi-allocation principal lease.
    pub const fn reservation_session_id(&self) -> Option<[u8; 16]> {
        if self.subject.requires_reservation() {
            Some(self.session_id)
        } else {
            None
        }
    }

    /// Return `true` when this request authenticated via an unlinkable anonymous reservation ticket.
    pub const fn is_anonymous(&self) -> bool {
        self.subject.is_anonymous()
    }
}
