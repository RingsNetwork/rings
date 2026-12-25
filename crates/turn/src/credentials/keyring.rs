//! Bounded ticket-key retention: a key ID is reusable only after every locally issued ticket
//! expires and every authentication lease is released. Operator-supplied keys have an unknown
//! external issuance horizon and remain pinned. At most all 256 wire key IDs can be retained.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use rand::CryptoRng;
use rand::RngCore;
use rings_identity::utils::Clock;
use rings_identity::utils::SystemClock;
use rings_identity::utils::SystemEntropy;
use rings_identity::Error;
use rings_identity::Result;
use zeroize::Zeroizing;

use super::encode_turn_credential_secret;
use super::StatelessTurnTicket;
use super::TurnCredentials;
use super::TurnTicketClaims;
use super::TurnTicketSubject;
use super::STATELESS_TURN_TICKET_BYTES;
use super::TURN_STATELESS_TICKET_AAD_PREFIX;
use super::TURN_TICKET_KEY_BYTES;

#[cfg(test)]
mod tests;

/// A requested key rotation cannot preserve all outstanding credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnTicketKeyRotationError {
    /// The requested ID still belongs to an active, pinned, unexpired, or leased key.
    KeyIdInUse(u8),
    /// Every wire key ID is still retained; rotation must wait for a key to retire.
    CapacityReached,
}

impl std::fmt::Display for TurnTicketKeyRotationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeyIdInUse(id) => write!(f, "TURN ticket key ID {id} is still in use"),
            Self::CapacityReached => f.write_str("all 256 TURN ticket key IDs are still in use"),
        }
    }
}

impl std::error::Error for TurnTicketKeyRotationError {}

/// Secret and issuance state shared by clones of a keyring and its authentication leases.
struct TicketKey {
    /// Zeroized when the last owner releases this key.
    secret: Zeroizing<[u8; TURN_TICKET_KEY_BYTES]>,
    /// Maximum expiry of every successful local seal under this key.
    latest_issued_expiry: AtomicU64,
    /// Shared across keyring clones so they never reuse an in-process nonce counter.
    seal_counter: AtomicU64,
    /// External issuers can mint tickets whose expiration this process cannot observe.
    externally_issued: bool,
}

impl TicketKey {
    /// Build one key's shared state before installing it in the ring.
    fn new(secret: Zeroizing<[u8; TURN_TICKET_KEY_BYTES]>, externally_issued: bool) -> Self {
        Self {
            secret,
            latest_issued_expiry: AtomicU64::new(0),
            seal_counter: AtomicU64::new(0),
            externally_issued,
        }
    }

    /// Acquire uniqueness before reading expiry: a last cloned issuer may seal and drop its
    /// key concurrently. Unique ownership synchronizes that release and excludes further seals.
    fn can_retire(key: &mut Arc<Self>, now_ms: u128) -> bool {
        Arc::get_mut(key).is_some_and(|key| {
            !key.externally_issued && now_ms > u128::from(*key.latest_issued_expiry.get_mut())
        })
    }
}

/// Keeps a ticket key decryptable through an authenticated request, allocation, or replay cache.
/// Cloning extends the same retention lifetime; dropping the last lease permits retirement.
#[derive(Clone)]
pub(crate) struct TurnTicketKeyLease {
    /// Ownership alone retains the key; the lease does not expose its secret.
    _key: Arc<TicketKey>,
}

/// Rotating symmetric `ChaCha20-Poly1305` keys for [`StatelessTurnTicket`]s.
///
/// Locally generated keys remain until all issued tickets expire and all authentication leases
/// end. Explicit operator keys remain pinned because separate issuers can mint unseen tickets.
/// Rotation fails instead of replacing a retained key ID. The `u8` wire ID bounds the ring to
/// 256 keys. Clones share keys, issuance horizons, and nonce counters; a clone also retains its
/// keys until it releases them, so either clone may continue sealing safely.
#[derive(Clone)]
pub struct TurnTicketKeyring {
    /// Identifier of the active sealing key.
    active_key_id: u8,
    /// Active key, always present without a fallible map lookup.
    active_key: Arc<TicketKey>,
    /// Inactive keys, each with an ID different from `active_key_id`.
    retained_keys: BTreeMap<u8, Arc<TicketKey>>,
}

impl std::fmt::Debug for TurnTicketKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnTicketKeyring")
            .field("active_key_id", &self.active_key_id)
            .field("retained_key_ids", &self.retained_keys.keys())
            .finish()
    }
}

impl Default for TurnTicketKeyring {
    fn default() -> Self {
        Self::random()
    }
}

impl TurnTicketKeyring {
    /// Generate a fresh locally issued keyring (`active_key_id = 0`) using [`SystemEntropy`].
    pub fn random() -> Self {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Generate a fresh locally issued keyring (`active_key_id = 0`) from `rng`.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Self {
        let mut key = Zeroizing::new([0u8; TURN_TICKET_KEY_BYTES]);
        rng.fill_bytes(key.as_mut_slice());
        Self::with_key(0, key, false)
    }

    /// Construct a keyring from an explicit operator key.
    ///
    /// This key remains pinned across rotations: a separate issuer may mint valid tickets
    /// under the same key without this keyring observing their expiry.
    pub fn from_active_key(key_id: u8, key: [u8; TURN_TICKET_KEY_BYTES]) -> Self {
        Self::with_key(key_id, Zeroizing::new(key), true)
    }

    /// Initialize a keyring with its sole active key.
    fn with_key(key_id: u8, key: Zeroizing<[u8; TURN_TICKET_KEY_BYTES]>, pinned: bool) -> Self {
        Self {
            active_key_id: key_id,
            active_key: Arc::new(TicketKey::new(key, pinned)),
            retained_keys: BTreeMap::new(),
        }
    }

    /// Parse a pinned 32-byte hex-encoded operator key (with optional `0x` prefix).
    pub fn from_hex_key(key_id: u8, hex_str: &str) -> Result<Self> {
        let trimmed = hex_str
            .trim()
            .strip_prefix("0x")
            .or_else(|| hex_str.trim().strip_prefix("0X"))
            .unwrap_or_else(|| hex_str.trim());
        let raw =
            Zeroizing::new(hex::decode(trimmed).map_err(|_| {
                Error::Crypto(rings_crypto::error::CryptoError::PrivateKeyBadFormat)
            })?);
        if raw.len() != TURN_TICKET_KEY_BYTES {
            return Err(Error::Crypto(
                rings_crypto::error::CryptoError::PrivateKeyBadFormat,
            ));
        }
        let mut key = Zeroizing::new([0u8; TURN_TICKET_KEY_BYTES]);
        key.copy_from_slice(&raw);
        Ok(Self::with_key(key_id, key, true))
    }

    /// Return the active `key_id`.
    pub const fn active_key_id(&self) -> u8 {
        self.active_key_id
    }

    /// Install a pinned operator key without revoking outstanding tickets or allocations.
    ///
    /// Returns [`TurnTicketKeyRotationError::KeyIdInUse`] if the ID is still retained. Explicit
    /// keys may have independent issuers and remain pinned; automatic rotation generates local
    /// keys whose retirement horizon can instead be tracked.
    pub fn rotate(
        &mut self,
        next_key_id: u8,
        next_key: [u8; TURN_TICKET_KEY_BYTES],
    ) -> std::result::Result<(), TurnTicketKeyRotationError> {
        self.rotate_at(next_key_id, next_key, SystemClock.now_ms())
    }

    /// Install an operator key using the caller's clock for retirement of old local keys.
    pub(crate) fn rotate_at(
        &mut self,
        next_key_id: u8,
        next_key: [u8; TURN_TICKET_KEY_BYTES],
        now_ms: u128,
    ) -> std::result::Result<(), TurnTicketKeyRotationError> {
        let next_key = Zeroizing::new(next_key);
        self.prune_retired(now_ms);
        if next_key_id == self.active_key_id || self.retained_keys.contains_key(&next_key_id) {
            return Err(TurnTicketKeyRotationError::KeyIdInUse(next_key_id));
        }
        self.install(next_key_id, TicketKey::new(next_key, true));
        Ok(())
    }

    /// Generate a local key at the next reusable wire ID, or defer when all IDs are retained.
    #[cfg(any(test, all(feature = "server", not(target_family = "wasm"))))]
    pub(crate) fn rotate_generated_at(
        &mut self,
        now_ms: u128,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> std::result::Result<u8, TurnTicketKeyRotationError> {
        self.prune_retired(now_ms);
        let next_key_id = (1..=u8::MAX)
            .map(|offset| self.active_key_id.wrapping_add(offset))
            .find(|id| !self.retained_keys.contains_key(id))
            .ok_or(TurnTicketKeyRotationError::CapacityReached)?;
        let mut key = Zeroizing::new([0u8; TURN_TICKET_KEY_BYTES]);
        rng.fill_bytes(key.as_mut_slice());
        self.install(next_key_id, TicketKey::new(key, false));
        Ok(next_key_id)
    }

    /// Retire only inactive keys with no remaining tickets, clones, or authentication leases.
    fn prune_retired(&mut self, now_ms: u128) {
        self.retained_keys
            .retain(|_, key| !TicketKey::can_retire(key, now_ms));
    }

    /// Move the active key to retention and install an unused ID.
    fn install(&mut self, next_key_id: u8, next_key: TicketKey) {
        let previous_key = std::mem::replace(&mut self.active_key, Arc::new(next_key));
        self.retained_keys.insert(self.active_key_id, previous_key);
        self.active_key_id = next_key_id;
    }

    /// Open and authenticate a ticket with a bounded lookup among at most 256 keys.
    pub fn open(&self, ticket: &StatelessTurnTicket) -> Result<TurnTicketClaims> {
        self.open_with_lease(ticket).map(|(claims, _)| claims)
    }

    /// Atomically open a ticket and retain its key for the authenticated operation's lifetime.
    pub(crate) fn open_with_lease(
        &self,
        ticket: &StatelessTurnTicket,
    ) -> Result<(TurnTicketClaims, TurnTicketKeyLease)> {
        let raw = ticket.as_bytes();
        let key_id = ticket.key_id();
        let key = if key_id == self.active_key_id {
            &self.active_key
        } else {
            self.retained_keys.get(&key_id).ok_or(Error::Crypto(
                rings_crypto::error::CryptoError::VerifySignatureFailed,
            ))?
        };
        let nonce_slice = raw.get(1..13).ok_or(Error::Decode)?;
        let ct_slice = raw
            .get(13..STATELESS_TURN_TICKET_BYTES)
            .ok_or(Error::Decode)?;
        let aad = ticket_aad_for_key_id(key_id);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(key.secret.as_slice()));
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(Nonce::from_slice(nonce_slice), Payload {
                    msg: ct_slice,
                    aad: &aad,
                })
                .map_err(|_| {
                    Error::Crypto(rings_crypto::error::CryptoError::VerifySignatureFailed)
                })?,
        );
        let claims = TurnTicketClaims::decode_bytes(&plaintext)?;
        Ok((claims, TurnTicketKeyLease {
            _key: Arc::clone(key),
        }))
    }

    /// Seal `claims` under the active symmetric key using `rng` mixed with a monotonic 64-bit
    /// counter for the 96-bit AEAD nonce.
    pub fn seal_with_rng(
        &self,
        claims: &TurnTicketClaims,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<StatelessTurnTicket> {
        let mut nonce_bytes = [0u8; 12];
        rng.fill_bytes(&mut nonce_bytes);
        let seq = self.active_key.seal_counter.fetch_add(1, Ordering::Relaxed);
        if let Some(tail) = nonce_bytes.get_mut(4..12) {
            for (dst, src) in tail.iter_mut().zip(seq.to_be_bytes()) {
                *dst ^= src;
            }
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.active_key.secret.as_slice()));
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
        self.active_key
            .latest_issued_expiry
            .fetch_max(claims.expires_at_ms, Ordering::Relaxed);
        Ok(StatelessTurnTicket(sealed))
    }

    /// Seal `claims` under the active symmetric key using [`SystemEntropy`].
    pub fn seal(&self, claims: &TurnTicketClaims) -> Result<StatelessTurnTicket> {
        self.seal_with_rng(claims, &mut SystemEntropy)
    }

    /// Directly mint a [`StatelessTurnTicket`] and ready-to-use [`TurnCredentials`] for `subject`
    /// using `rng` (intended for TURN operators pre-issuing bootstrap credentials).
    pub fn mint_credentials_with_rng(
        &self,
        subject: TurnTicketSubject,
        expires_at_ms: u64,
        rng: &mut (impl RngCore + CryptoRng),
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

/// Bind the key ID into the domain-separated AEAD additional authenticated data.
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
