//! Control-plane `Secp256k1MlKem768` ticket encapsulation, client authorization proofs, and
//! [`TurnTicketAuthority`] issuance (#1403).

use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;

use rand::CryptoRng;
use rand::RngCore;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768Ciphertext;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::delegation::Account;
use rings_core::delegation::DelegateeKey;
use rings_core::delegation::Delegation;
use rings_core::dht::Did;
use rings_core::ecc::keccak256;
use rings_core::ecc::keys::SigningSecretKey;
use rings_core::ecc::SecretKey;
use rings_core::error::Error;
use rings_core::error::Result;
use rings_core::utils::SharedClock;
use rings_core::utils::SystemClock;
use rings_core::utils::SystemEntropy;
use serde::Deserialize;
use serde::Serialize;
use zeroize::Zeroizing;

use super::derive_turn_credential_secret;
use super::encode_turn_credential_secret;
use super::extract_turn_server_kem_pubkey;
use super::has_legacy_turn_pubkey_query_param;
use super::has_turn_kem_query_param;
use super::StatelessTurnTicket;
use super::TurnCredentials;
use super::TurnTicketClaims;
#[cfg(all(feature = "server", not(target_family = "wasm")))]
use super::TurnTicketKeyLease;
use super::TurnTicketKeyRotationError;
use super::TurnTicketKeyring;
use super::TurnTicketSubject;
use super::TURN_KEM_DOMAIN;
use super::TURN_TICKET_AUTH_DOMAIN;

/// Default upper bound in milliseconds applied to `PrincipalLease` tickets (`24h`).
///
/// Ensures root `Account`-proof leases never receive an unbounded `u64::MAX` expiry that would
/// permanently pin symmetric ticket keys in [`TurnTicketKeyring`].
pub const DEFAULT_MAX_LEASE_TTL_MS: u64 = 24 * 60 * 60 * 1_000;

/// Maximum number of key-generation attempts in [`generate_kem_secret_key`] before returning an error.
pub const MAX_KEM_KEYGEN_ATTEMPTS: usize = 16;

/// Error returned when [`generate_kem_secret_key`] exhausts its bounded retry budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnKemKeygenError {
    /// Exhausted [`MAX_KEM_KEYGEN_ATTEMPTS`] attempts without producing a valid hybrid KEM key.
    AttemptsExhausted {
        /// Number of attempts performed before giving up.
        attempts: usize,
    },
}

impl std::fmt::Display for TurnKemKeygenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AttemptsExhausted { attempts } => write!(
                f,
                "failed to generate Secp256k1MlKem768SecretKey after {attempts} attempts"
            ),
        }
    }
}

impl std::error::Error for TurnKemKeygenError {}

/// Pack the domain-separated control-plane transcript signed by a client identity (`HybridDelegateeKey`,
/// `DelegateeKey`, or `Account`) when requesting an authenticated [`StatelessTurnTicket`].
///
/// Binds the signature to the exact `kem_capsule` (`keccak256`), the target TURN server's
/// `Secp256k1MlKem768PublicKey` (`keccak256`), and the requested grant semantics (`reservation` vs
/// `lease` and `ttl_ms`).
pub fn pack_turn_ticket_auth(
    kem_capsule: &Secp256k1MlKem768Ciphertext,
    server_kem_pubkey: &Secp256k1MlKem768PublicKey,
    is_lease: bool,
    ttl_ms: Option<u64>,
) -> Vec<u8> {
    let capsule_digest = hex::encode(keccak256(&kem_capsule.to_bytes()));
    let server_digest = hex::encode(keccak256(&server_kem_pubkey.to_bytes()));
    let mode_tag = if is_lease { "lease" } else { "reservation" };
    let ttl_str = match ttl_ms {
        Some(ms) => ms.to_string(),
        None => "unbounded".to_string(),
    };
    format!("{TURN_TICKET_AUTH_DOMAIN}\n{mode_tag}\n{ttl_str}\n{capsule_digest}\n{server_digest}")
        .into_bytes()
}

/// Cryptographic client identity proof carried in an authenticated control-plane ticket request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnClientProof {
    /// Post-quantum hybrid session delegation (`DelegateeKey`, `Secp256k1MlDsa44`).
    Delegation {
        /// Public hybrid delegation record.
        delegation: Delegation,
        /// `2,485`-byte hybrid session signature over [`pack_turn_ticket_auth`].
        signature: Vec<u8>,
    },
    /// Direct root `Account` signature (`Secp256k1`, `Eip191`, `Bip137`, `Secp256r1`, `Ed25519`,
    /// `Bls12381`, `MlDsa44`, or `SlhDsaSha2_128s`).
    Account {
        /// Authorizing root account.
        account: Account,
        /// Raw account signature over [`pack_turn_ticket_auth`].
        signature: Vec<u8>,
    },
}

impl TurnClientProof {
    /// Verify this client proof against `transcript` at `at_ms`, returning `(did, auth_expires_cap_ms)`.
    pub fn verify_at(&self, transcript: &[u8], at_ms: u128) -> Result<(Did, u64)> {
        match self {
            Self::Delegation {
                delegation,
                signature,
            } => {
                delegation.verify_at(transcript, signature, at_ms)?;
                let cap_ms = u64::try_from(delegation.expires_at_ms()).unwrap_or(u64::MAX);
                Ok((delegation.delegator_did(), cap_ms))
            }
            Self::Account { account, signature } => {
                let verifier = account.account_verifier();
                if !verifier.verify(transcript, signature) {
                    return Err(Error::Crypto(
                        rings_core::crypto::error::CryptoError::VerifySignatureFailed,
                    ));
                }
                Ok((verifier.did(), u64::MAX))
            }
        }
    }
}

/// Sum type encoding exact legal ticket-request intents (eliminating `(Anonymous, Lease)` cross-terms).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnTicketIntent {
    /// Unlinkable single-use reservation (`turn.ticket` onion invoke).
    AnonymousReservation {
        /// Requested reservation lifetime in milliseconds (`> 0`).
        ttl_ms: u64,
    },
    /// Single-use reservation bound to an authenticated Rings principal.
    AuthenticatedReservation {
        /// Requested reservation lifetime in milliseconds (`> 0`).
        ttl_ms: u64,
        /// Client identity proof signing the KEM capsule and target server.
        auth: TurnClientProof,
    },
    /// Multi-allocation session or account lease bound to an authenticated Rings principal.
    AuthenticatedLease {
        /// Optional upper bound on lease lifetime in milliseconds (`None` inherits delegation/account cap).
        ttl_ms: Option<u64>,
        /// Client identity proof signing the KEM capsule and target server.
        auth: TurnClientProof,
    },
}

impl TurnTicketIntent {
    /// Return `true` when this intent mints a single-use ticket whose `session_id` must be
    /// registered in `TurnAllocationCore::reserve_ticket` before `Allocate`.
    pub const fn requires_reservation(&self) -> bool {
        matches!(
            self,
            Self::AnonymousReservation { .. } | Self::AuthenticatedReservation { .. }
        )
    }
}

/// Control-plane request encapsulating a hybrid post-quantum shared secret to a TURN server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTicketControlRequest {
    /// `1,121`-byte `Secp256k1MlKem768` ciphertext encapsulated to the TURN server.
    pub kem_capsule: Secp256k1MlKem768Ciphertext,
    /// Requested ticket mode, TTL, and optional client proof.
    pub intent: TurnTicketIntent,
}

/// Control-plane grant returned by a TURN server after decapsulating `kem_capsule` and sealing a
/// [`StatelessTurnTicket`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedTurnTicket {
    /// `90`-byte symmetric AEAD-sealed session ticket (`USERNAME = tkt-<base58>`).
    pub ticket: StatelessTurnTicket,
    /// `16`-byte random session identifier.
    pub session_id: [u8; 16],
    /// `16`-byte `HKDF-SHA256` salt used with `ss_turn` to derive `credential`.
    pub credential_seed: [u8; 16],
    /// Effective ticket expiration timestamp in Unix epoch milliseconds.
    pub expires_at_ms: u64,
}

/// Client-side ephemeral state retaining `ss_turn` while a control-plane ticket request is in flight.
pub struct PendingTurnKemClient {
    /// Zeroizing 32-byte hybrid KEM shared secret (`Secp256k1MlKem768`).
    ss_turn: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for PendingTurnKemClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingTurnKemClient")
            .field("ss_turn", &"<redacted>")
            .finish()
    }
}

impl PendingTurnKemClient {
    /// Encapsulate a fresh `(PendingTurnKemClient, Secp256k1MlKem768Ciphertext)` to
    /// `server_kem_pubkey` using `rng`.
    pub fn encapsulate_capsule_with_rng(
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(Self, Secp256k1MlKem768Ciphertext)> {
        let (capsule, ss_turn) = server_kem_pubkey.encapsulate_with_rng(TURN_KEM_DOMAIN, rng)?;
        Ok((Self { ss_turn }, capsule))
    }

    /// Encapsulate a fresh `(PendingTurnKemClient, Secp256k1MlKem768Ciphertext)` to
    /// `server_kem_pubkey` using [`SystemEntropy`].
    pub fn encapsulate_capsule(
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
    ) -> Result<(Self, Secp256k1MlKem768Ciphertext)> {
        Self::encapsulate_capsule_with_rng(server_kem_pubkey, &mut SystemEntropy)
    }

    /// Prepare an unlinkable anonymous reservation request for `server_kem_pubkey` using `rng`.
    pub fn prepare_anonymous_reservation_with_rng(
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: u64,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(Self, TurnTicketControlRequest)> {
        if ttl_ms == 0 {
            return Err(Error::InvalidMessage(
                "TURN ticket reservation ttl_ms must be non-zero".to_string(),
            ));
        }
        let (pending, kem_capsule) = Self::encapsulate_capsule_with_rng(server_kem_pubkey, rng)?;
        Ok((pending, TurnTicketControlRequest {
            kem_capsule,
            intent: TurnTicketIntent::AnonymousReservation { ttl_ms },
        }))
    }

    /// Prepare an unlinkable anonymous reservation request for `server_kem_pubkey` using [`SystemEntropy`].
    pub fn prepare_anonymous_reservation(
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: u64,
    ) -> Result<(Self, TurnTicketControlRequest)> {
        Self::prepare_anonymous_reservation_with_rng(server_kem_pubkey, ttl_ms, &mut SystemEntropy)
    }

    /// Derive RFC 5389 [`TurnCredentials`] from an [`IssuedTurnTicket`] and `self.ss_turn`.
    pub fn into_turn_credentials(&self, issued: &IssuedTurnTicket) -> Result<TurnCredentials> {
        let secret = derive_turn_credential_secret(&self.ss_turn, &issued.credential_seed)?;
        let credential = encode_turn_credential_secret(&secret)?;
        let username = issued.ticket.to_stun_username()?;
        Ok(TurnCredentials {
            username,
            credential,
        })
    }
}

/// Build an authenticated single-use reservation request from an encapsulation + signing step.
fn build_authenticated_reservation(
    server_kem_pubkey: &Secp256k1MlKem768PublicKey,
    ttl_ms: u64,
    encapsulate: impl FnOnce() -> Result<(PendingTurnKemClient, Secp256k1MlKem768Ciphertext)>,
    sign_proof: impl FnOnce(&[u8]) -> Result<TurnClientProof>,
) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)> {
    if ttl_ms == 0 {
        return Err(Error::InvalidMessage(
            "TURN ticket reservation ttl_ms must be non-zero".to_string(),
        ));
    }
    let (pending, kem_capsule) = encapsulate()?;
    let transcript = pack_turn_ticket_auth(&kem_capsule, server_kem_pubkey, false, Some(ttl_ms));
    let auth = sign_proof(&transcript)?;
    Ok((pending, TurnTicketControlRequest {
        kem_capsule,
        intent: TurnTicketIntent::AuthenticatedReservation { ttl_ms, auth },
    }))
}

/// Build an authenticated session/account lease request from an encapsulation + signing step.
fn build_authenticated_lease(
    server_kem_pubkey: &Secp256k1MlKem768PublicKey,
    ttl_ms: Option<u64>,
    encapsulate: impl FnOnce() -> Result<(PendingTurnKemClient, Secp256k1MlKem768Ciphertext)>,
    sign_proof: impl FnOnce(&[u8]) -> Result<TurnClientProof>,
) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)> {
    if ttl_ms == Some(0) {
        return Err(Error::InvalidMessage(
            "TURN ticket lease ttl_ms must be non-zero when specified".to_string(),
        ));
    }
    let (pending, kem_capsule) = encapsulate()?;
    let transcript = pack_turn_ticket_auth(&kem_capsule, server_kem_pubkey, true, ttl_ms);
    let auth = sign_proof(&transcript)?;
    Ok((pending, TurnTicketControlRequest {
        kem_capsule,
        intent: TurnTicketIntent::AuthenticatedLease { ttl_ms, auth },
    }))
}

/// Client identity capable of signing authenticated control-plane TURN ticket requests.
pub trait TurnClientSigner {
    /// Sign `transcript` using [`SystemEntropy`] and return a [`TurnClientProof`].
    fn sign_turn_client_proof(&self, transcript: &[u8]) -> Result<TurnClientProof>;

    /// Sign `transcript` using `rng` and return a [`TurnClientProof`].
    fn sign_turn_client_proof_with_rng(
        &self,
        transcript: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<TurnClientProof>
    where
        Self: Sized,
    {
        let _ = rng;
        self.sign_turn_client_proof(transcript)
    }

    /// Prepare an authenticated single-use reservation request for `server_kem_pubkey` using `rng`.
    fn prepare_turn_reservation_with_rng(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: u64,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)>
    where
        Self: Sized,
    {
        let (pending, kem_capsule) = if ttl_ms == 0 {
            return Err(Error::InvalidMessage(
                "TURN ticket reservation ttl_ms must be non-zero".to_string(),
            ));
        } else {
            PendingTurnKemClient::encapsulate_capsule_with_rng(server_kem_pubkey, rng)?
        };
        build_authenticated_reservation(
            server_kem_pubkey,
            ttl_ms,
            || Ok((pending, kem_capsule)),
            |transcript| self.sign_turn_client_proof_with_rng(transcript, rng),
        )
    }

    /// Prepare an authenticated single-use reservation request using [`SystemEntropy`].
    fn prepare_turn_reservation(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: u64,
    ) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)> {
        build_authenticated_reservation(
            server_kem_pubkey,
            ttl_ms,
            || PendingTurnKemClient::encapsulate_capsule(server_kem_pubkey),
            |transcript| self.sign_turn_client_proof(transcript),
        )
    }

    /// Prepare an authenticated session/account lease request for `server_kem_pubkey` using `rng`.
    fn prepare_turn_lease_with_rng(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: Option<u64>,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)>
    where
        Self: Sized,
    {
        let (pending, kem_capsule) = if ttl_ms == Some(0) {
            return Err(Error::InvalidMessage(
                "TURN ticket lease ttl_ms must be non-zero when specified".to_string(),
            ));
        } else {
            PendingTurnKemClient::encapsulate_capsule_with_rng(server_kem_pubkey, rng)?
        };
        build_authenticated_lease(
            server_kem_pubkey,
            ttl_ms,
            || Ok((pending, kem_capsule)),
            |transcript| self.sign_turn_client_proof_with_rng(transcript, rng),
        )
    }

    /// Prepare an authenticated session/account lease request using [`SystemEntropy`].
    fn prepare_turn_lease(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: Option<u64>,
    ) -> Result<(PendingTurnKemClient, TurnTicketControlRequest)> {
        build_authenticated_lease(
            server_kem_pubkey,
            ttl_ms,
            || PendingTurnKemClient::encapsulate_capsule(server_kem_pubkey),
            |transcript| self.sign_turn_client_proof(transcript),
        )
    }
}

impl TurnClientSigner for DelegateeKey {
    fn sign_turn_client_proof(&self, transcript: &[u8]) -> Result<TurnClientProof> {
        self.sign_turn_client_proof_with_rng(transcript, &mut SystemEntropy)
    }

    fn sign_turn_client_proof_with_rng(
        &self,
        transcript: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<TurnClientProof> {
        let sig = self.sign_with_rng(transcript, rng)?;
        Ok(TurnClientProof::Delegation {
            delegation: self.delegation(),
            signature: sig.to_vec(),
        })
    }
}

impl TurnClientSigner for SecretKey {
    fn sign_turn_client_proof(&self, transcript: &[u8]) -> Result<TurnClientProof> {
        let did = Did::from(self.address());
        let sig = self.sign_raw(transcript)?;
        Ok(TurnClientProof::Account {
            account: Account::Secp256k1(did),
            signature: sig.to_vec(),
        })
    }
}

impl TurnClientSigner for SigningSecretKey {
    fn sign_turn_client_proof(&self, transcript: &[u8]) -> Result<TurnClientProof> {
        self.sign_turn_client_proof_with_rng(transcript, &mut SystemEntropy)
    }

    fn sign_turn_client_proof_with_rng(
        &self,
        transcript: &[u8],
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<TurnClientProof> {
        let account = Account::from(self.public_key()?);
        let signature = match self {
            Self::MlDsa44(sk) => sk.sign_with_rng(transcript, rng)?.to_vec(),
            Self::SlhDsaSha2_128s(sk) => sk.sign_with_rng(transcript, rng)?.to_vec(),
            other => other.sign_raw(transcript)?,
        };
        Ok(TurnClientProof::Account { account, signature })
    }
}

/// Control-plane lease minter exchanging [`TurnTicketIntent::AuthenticatedLease`] requests for
/// [`IssuedTurnTicket`] grants.
///
/// Single-use reservations (`AnonymousReservation` and `AuthenticatedReservation`) must be issued
/// through `TurnServer::issue_control_ticket` (or `TurnServer::reserve_exit_session`) so their
/// `session_id` is registered atomically in `TurnAllocationCore`.
pub trait TurnTicketMinter: std::fmt::Debug + Send + Sync {
    /// Validate an `AuthenticatedLease` `request` and mint an [`IssuedTurnTicket`] for
    /// `server_kem_pubkey`.
    fn mint_turn_ticket(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        request: &TurnTicketControlRequest,
    ) -> Result<IssuedTurnTicket>;

    /// Issue lease [`TurnCredentials`] for `signer` against `server_kem_pubkey`.
    fn issue_lease_credentials_for(
        &self,
        signer: &dyn TurnClientSigner,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        ttl_ms: Option<u64>,
    ) -> Result<TurnCredentials> {
        let (pending, request) = signer.prepare_turn_lease(server_kem_pubkey, ttl_ms)?;
        let issued = self.mint_turn_ticket(server_kem_pubkey, &request)?;
        pending.into_turn_credentials(&issued)
    }

    /// Resolve every `turn://...?kem=<Secp256k1MlKem768PublicKey>` entry in `ice_servers` into a
    /// signed `turn://tkt-...:<credential>@host:port` URI using `signer`, failing closed on
    /// malformed `?kem=` or removed legacy `?pubkey=` query parameters.
    fn issue_ice_servers(
        &self,
        signer: &dyn TurnClientSigner,
        ice_servers: &str,
    ) -> Result<String> {
        let trimmed = ice_servers.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        let mut out = Vec::new();
        for entry in trimmed.split(';') {
            let entry = entry.trim();
            if has_legacy_turn_pubkey_query_param(entry) {
                return Err(Error::InvalidMessage(format!(
                    "legacy classical ?pubkey= TURN query parameter is not supported in '{entry}'; use ?kem="
                )));
            }
            let maybe_kem_pk = if has_turn_kem_query_param(entry) {
                Some(extract_turn_server_kem_pubkey(entry).ok_or_else(|| {
                    Error::InvalidMessage(format!(
                        "invalid TURN server ?kem= public key in '{entry}'"
                    ))
                })?)
            } else {
                extract_turn_server_kem_pubkey(entry)
            };
            if let Some(server_kem_pk) = maybe_kem_pk {
                let creds = self.issue_lease_credentials_for(signer, &server_kem_pk, None)?;
                out.push(creds.apply_to_ice_server_url(entry));
            } else {
                out.push(entry.to_string());
            }
        }
        Ok(out.join(";"))
    }
}

impl<T: TurnTicketMinter + ?Sized> TurnTicketMinter for &T {
    fn mint_turn_ticket(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        request: &TurnTicketControlRequest,
    ) -> Result<IssuedTurnTicket> {
        (**self).mint_turn_ticket(server_kem_pubkey, request)
    }
}

impl<T: TurnTicketMinter + ?Sized> TurnTicketMinter for std::sync::Arc<T> {
    fn mint_turn_ticket(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        request: &TurnTicketControlRequest,
    ) -> Result<IssuedTurnTicket> {
        (**self).mint_turn_ticket(server_kem_pubkey, request)
    }
}

/// Generate a fresh [`Secp256k1MlKem768SecretKey`] from `rng`, returning
/// [`TurnKemKeygenError::AttemptsExhausted`] if [`MAX_KEM_KEYGEN_ATTEMPTS`] attempts fail.
pub fn generate_kem_secret_key(
    rng: &mut (impl RngCore + CryptoRng),
) -> std::result::Result<Secp256k1MlKem768SecretKey, TurnKemKeygenError> {
    for _ in 0..MAX_KEM_KEYGEN_ATTEMPTS {
        if let Ok(key) = Secp256k1MlKem768SecretKey::random_with_rng(rng) {
            return Ok(key);
        }
    }
    Err(TurnKemKeygenError::AttemptsExhausted {
        attempts: MAX_KEM_KEYGEN_ATTEMPTS,
    })
}

/// Internal infallible keygen helper used only by `Default` / `random` constructors with a bounded
/// retry loop.
#[allow(clippy::expect_used)]
pub(crate) fn generate_kem_secret_key_infallible(
    rng: &mut (impl RngCore + CryptoRng),
) -> Secp256k1MlKem768SecretKey {
    generate_kem_secret_key(rng).expect("CSPRNG Secp256k1MlKem768 key generation failed")
}

/// Control-plane TURN ticket authority holding the server's `Secp256k1MlKem768SecretKey` and
/// rotating symmetric [`TurnTicketKeyring`].
///
/// Note: `TurnTicketAuthority` is the policy-free cryptographic primitive compiled on both native
/// and `wasm32` targets; production TURN servers wrap it inside `DelegationAuthHandler` /
/// `TurnServer` to enforce `TurnAdmissionPolicy` and `TurnAllocationCore` reservation state.
pub struct TurnTicketAuthority {
    /// Server's hybrid post-quantum KEM decapsulation secret key (which caches its validated public key).
    server_kem_key: Secp256k1MlKem768SecretKey,
    /// Rotating `ChaCha20-Poly1305` keyring sealing and opening [`StatelessTurnTicket`]s.
    keyring: RwLock<TurnTicketKeyring>,
    /// Optional upper bound in milliseconds applied to `PrincipalLease` tickets
    /// (defaults to `Some(DEFAULT_MAX_LEASE_TTL_MS)` = `24h`).
    max_lease_ttl_ms: Option<u64>,
    /// Shared clock sampled when minting tickets via [`TurnTicketMinter`].
    clock: SharedClock,
}

impl std::fmt::Debug for TurnTicketAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keyring_dbg = self.keyring.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("TurnTicketAuthority")
            .field("server_kem_pubkey", self.server_kem_key.public_key_ref())
            .field("keyring", &*keyring_dbg)
            .field("max_lease_ttl_ms", &self.max_lease_ttl_ms)
            .finish()
    }
}

impl Default for TurnTicketAuthority {
    fn default() -> Self {
        Self::random()
    }
}

impl TurnTicketAuthority {
    /// Construct a [`TurnTicketAuthority`] with fresh random KEM and symmetric AEAD keys.
    pub fn random() -> Self {
        Self::random_with_rng(&mut SystemEntropy)
    }

    /// Construct a [`TurnTicketAuthority`] with fresh random keys and an explicit `clock`.
    pub fn with_clock(clock: SharedClock) -> Self {
        let mut auth = Self::random();
        auth.clock = clock;
        auth
    }

    /// Keep direct authority calls on the same clock as the enclosing server's authentication.
    #[cfg(all(feature = "server", not(target_family = "wasm")))]
    pub(crate) fn with_time_source(mut self, clock: SharedClock) -> Self {
        self.clock = clock;
        self
    }

    /// Configure an upper bound in milliseconds applied to issued `PrincipalLease` tickets.
    pub const fn with_max_lease_ttl_ms(mut self, max_lease_ttl_ms: Option<u64>) -> Self {
        self.max_lease_ttl_ms = max_lease_ttl_ms;
        self
    }

    /// Return the configured upper bound in milliseconds for `PrincipalLease` tickets, if any.
    pub const fn max_lease_ttl_ms(&self) -> Option<u64> {
        self.max_lease_ttl_ms
    }

    /// Construct a [`TurnTicketAuthority`] with fresh random KEM and symmetric AEAD keys,
    /// returning a typed error if hybrid KEM key generation exhausts its retry budget.
    pub fn try_random() -> std::result::Result<Self, TurnKemKeygenError> {
        Self::try_random_with_rng(&mut SystemEntropy)
    }

    /// Construct a [`TurnTicketAuthority`] from `rng`, returning a typed error if hybrid KEM key
    /// generation exhausts its retry budget.
    pub fn try_random_with_rng(
        rng: &mut (impl RngCore + CryptoRng),
    ) -> std::result::Result<Self, TurnKemKeygenError> {
        let server_kem_key = generate_kem_secret_key(rng)?;
        let keyring = TurnTicketKeyring::random_with_rng(rng);
        Ok(Self {
            server_kem_key,
            keyring: RwLock::new(keyring),
            max_lease_ttl_ms: Some(DEFAULT_MAX_LEASE_TTL_MS),
            clock: Arc::new(SystemClock),
        })
    }

    /// Construct a [`TurnTicketAuthority`] from `rng`.
    pub fn random_with_rng(rng: &mut (impl RngCore + CryptoRng)) -> Self {
        let server_kem_key = generate_kem_secret_key_infallible(rng);
        let keyring = TurnTicketKeyring::random_with_rng(rng);
        Self {
            server_kem_key,
            keyring: RwLock::new(keyring),
            max_lease_ttl_ms: Some(DEFAULT_MAX_LEASE_TTL_MS),
            clock: Arc::new(SystemClock),
        }
    }

    /// Construct a [`TurnTicketAuthority`] from an explicit `server_kem_key` and `keyring`.
    pub fn new(
        server_kem_key: Secp256k1MlKem768SecretKey,
        keyring: TurnTicketKeyring,
    ) -> Result<Self> {
        Ok(Self {
            server_kem_key,
            keyring: RwLock::new(keyring),
            max_lease_ttl_ms: Some(DEFAULT_MAX_LEASE_TTL_MS),
            clock: Arc::new(SystemClock),
        })
    }

    /// Borrow the server's `Secp256k1MlKem768PublicKey` (`1,217` bytes).
    pub fn server_kem_pubkey(&self) -> &Secp256k1MlKem768PublicKey {
        self.server_kem_key.public_key_ref()
    }

    /// Borrow the server's `Secp256k1MlKem768SecretKey`.
    pub const fn server_kem_key(&self) -> &Secp256k1MlKem768SecretKey {
        &self.server_kem_key
    }

    /// Return the active symmetric `key_id` in the underlying [`TurnTicketKeyring`].
    pub fn active_ticket_key_id(&self) -> u8 {
        self.keyring
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .active_key_id()
    }

    /// Install a pinned operator key, failing if its ID still protects tickets or allocations.
    pub fn rotate_ticket_key(
        &self,
        next_key_id: u8,
        next_key: [u8; 32],
    ) -> std::result::Result<(), TurnTicketKeyRotationError> {
        self.rotate_ticket_key_at(next_key_id, next_key, self.clock.now_ms())
    }

    /// Rotate an operator key using the server's configured clock.
    pub(crate) fn rotate_ticket_key_at(
        &self,
        next_key_id: u8,
        next_key: [u8; 32],
        now_ms: u128,
    ) -> std::result::Result<(), TurnTicketKeyRotationError> {
        self.keyring
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .rotate_at(next_key_id, next_key, now_ms)
    }

    /// Generate a locally tracked rotation key without replacing a still-retained wire ID.
    #[cfg(all(feature = "server", not(target_family = "wasm")))]
    pub(crate) fn rotate_generated_ticket_key_at(
        &self,
        now_ms: u128,
    ) -> std::result::Result<u8, TurnTicketKeyRotationError> {
        self.keyring
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .rotate_generated_at(now_ms, &mut SystemEntropy)
    }

    /// Open and authenticate a [`StatelessTurnTicket`] in $O(1)$ symmetric CPU time.
    pub fn open_ticket(&self, ticket: &StatelessTurnTicket) -> Result<TurnTicketClaims> {
        self.keyring
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .open(ticket)
    }

    /// Open a ticket and acquire its retention lease under the same lock as rotation.
    #[cfg(all(feature = "server", not(target_family = "wasm")))]
    pub(crate) fn open_ticket_with_lease(
        &self,
        ticket: &StatelessTurnTicket,
    ) -> Result<(TurnTicketClaims, TurnTicketKeyLease)> {
        self.keyring
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .open_with_lease(ticket)
    }

    /// Directly mint operator-issued [`TurnCredentials`] for `subject` expiring at `expires_at_ms`.
    pub fn mint_direct_credentials(
        &self,
        subject: TurnTicketSubject,
        expires_at_ms: u64,
    ) -> Result<(StatelessTurnTicket, TurnCredentials)> {
        self.keyring
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .mint_credentials(subject, expires_at_ms)
    }

    /// Validate `request`, check `is_admitted` on any authenticated [`Did`], enforce
    /// `max_reservation_ttl_ms` and `max_lease_ttl_ms`, decapsulate `kem_capsule`, and seal a
    /// [`StatelessTurnTicket`] at `now_ms` using `rng`.
    pub fn issue_with_limits_at_with_rng(
        &self,
        request: &TurnTicketControlRequest,
        is_admitted: impl FnOnce(Did) -> bool,
        max_reservation_ttl_ms: Option<u64>,
        max_lease_ttl_ms: Option<u64>,
        now_ms: u128,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(IssuedTurnTicket, TurnTicketSubject)> {
        let (subject, expires_at_ms) = self.resolve_intent(
            &request.kem_capsule,
            &request.intent,
            is_admitted,
            max_reservation_ttl_ms,
            max_lease_ttl_ms,
            now_ms,
        )?;
        let ss_turn = self
            .server_kem_key
            .decapsulate(TURN_KEM_DOMAIN, &request.kem_capsule)?;
        let mut session_id = [0u8; 16];
        rng.fill_bytes(&mut session_id);
        let mut credential_seed = [0u8; 16];
        rng.fill_bytes(&mut credential_seed);
        let credential_secret = derive_turn_credential_secret(&ss_turn, &credential_seed)?;
        let claims = TurnTicketClaims {
            session_id,
            subject,
            credential_secret,
            expires_at_ms,
        };
        let ticket = self
            .keyring
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .seal_with_rng(&claims, rng)?;
        Ok((
            IssuedTurnTicket {
                ticket,
                session_id,
                credential_seed,
                expires_at_ms,
            },
            subject,
        ))
    }

    /// Validate `request`, check `is_admitted`, decapsulate `kem_capsule`, and seal a
    /// [`StatelessTurnTicket`] at `now_ms` using `rng` (inheriting `self.max_lease_ttl_ms`).
    pub fn issue_with_policy_at_with_rng(
        &self,
        request: &TurnTicketControlRequest,
        is_admitted: impl FnOnce(Did) -> bool,
        max_reservation_ttl_ms: Option<u64>,
        now_ms: u128,
        rng: &mut (impl RngCore + CryptoRng),
    ) -> Result<(IssuedTurnTicket, TurnTicketSubject)> {
        self.issue_with_limits_at_with_rng(
            request,
            is_admitted,
            max_reservation_ttl_ms,
            self.max_lease_ttl_ms,
            now_ms,
            rng,
        )
    }

    /// Validate `request` and seal a [`StatelessTurnTicket`] at `now_ms` using [`SystemEntropy`].
    pub fn issue_with_policy_at(
        &self,
        request: &TurnTicketControlRequest,
        is_admitted: impl FnOnce(Did) -> bool,
        max_reservation_ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<(IssuedTurnTicket, TurnTicketSubject)> {
        self.issue_with_policy_at_with_rng(
            request,
            is_admitted,
            max_reservation_ttl_ms,
            now_ms,
            &mut SystemEntropy,
        )
    }

    /// Issue a lease credential pair directly for `signer` at `now_ms`.
    pub fn issue_lease_credentials_at<S: TurnClientSigner + ?Sized>(
        &self,
        signer: &S,
        ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<TurnCredentials> {
        let (pending, request) = signer.prepare_turn_lease(self.server_kem_pubkey(), ttl_ms)?;
        let (issued, _) = self.issue_with_policy_at(&request, |_| true, None, now_ms)?;
        pending.into_turn_credentials(&issued)
    }

    /// Resolve `(subject, expires_at_ms)` exhaustively across [`TurnTicketIntent`].
    fn resolve_intent(
        &self,
        kem_capsule: &Secp256k1MlKem768Ciphertext,
        intent: &TurnTicketIntent,
        is_admitted: impl FnOnce(Did) -> bool,
        max_reservation_ttl_ms: Option<u64>,
        max_lease_ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<(TurnTicketSubject, u64)> {
        match intent {
            TurnTicketIntent::AnonymousReservation { ttl_ms } => {
                resolve_anonymous_reservation(*ttl_ms, max_reservation_ttl_ms, now_ms)
            }
            TurnTicketIntent::AuthenticatedReservation { ttl_ms, auth } => self
                .resolve_authenticated_reservation(
                    kem_capsule,
                    *ttl_ms,
                    auth,
                    is_admitted,
                    max_reservation_ttl_ms,
                    now_ms,
                ),
            TurnTicketIntent::AuthenticatedLease { ttl_ms, auth } => self
                .resolve_authenticated_lease(
                    kem_capsule,
                    *ttl_ms,
                    auth,
                    is_admitted,
                    max_lease_ttl_ms,
                    now_ms,
                ),
        }
    }

    /// Verify client proof, admission policy, and reservation TTL bounds for an authenticated reservation.
    fn resolve_authenticated_reservation(
        &self,
        kem_capsule: &Secp256k1MlKem768Ciphertext,
        ttl_ms: u64,
        auth: &TurnClientProof,
        is_admitted: impl FnOnce(Did) -> bool,
        max_reservation_ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<(TurnTicketSubject, u64)> {
        let clamped = clamp_nonzero_reservation_ttl(ttl_ms, max_reservation_ttl_ms)?;
        let transcript =
            pack_turn_ticket_auth(kem_capsule, self.server_kem_pubkey(), false, Some(ttl_ms));
        let (did, auth_cap_ms) = auth.verify_at(&transcript, now_ms)?;
        if !is_admitted(did) {
            return Err(Error::Crypto(
                rings_core::crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }
        let requested_exp =
            u64::try_from(now_ms.saturating_add(u128::from(clamped))).unwrap_or(u64::MAX);
        Ok((
            TurnTicketSubject::PrincipalReservation(did),
            requested_exp.min(auth_cap_ms),
        ))
    }

    /// Verify client proof, admission policy, and optional server lease cap for an authenticated lease.
    fn resolve_authenticated_lease(
        &self,
        kem_capsule: &Secp256k1MlKem768Ciphertext,
        ttl_ms: Option<u64>,
        auth: &TurnClientProof,
        is_admitted: impl FnOnce(Did) -> bool,
        max_lease_ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<(TurnTicketSubject, u64)> {
        if ttl_ms == Some(0) {
            return Err(Error::InvalidMessage(
                "TURN lease ttl_ms must be non-zero when specified".to_string(),
            ));
        }
        if max_lease_ttl_ms == Some(0) {
            return Err(Error::InvalidMessage(
                "TURN server max_lease_ttl_ms cap must be non-zero".to_string(),
            ));
        }
        let transcript = pack_turn_ticket_auth(kem_capsule, self.server_kem_pubkey(), true, ttl_ms);
        let (did, auth_cap_ms) = auth.verify_at(&transcript, now_ms)?;
        if !is_admitted(did) {
            return Err(Error::Crypto(
                rings_core::crypto::error::CryptoError::VerifySignatureFailed,
            ));
        }
        let mut exp = match ttl_ms {
            Some(ms) => {
                let req = u64::try_from(now_ms.saturating_add(u128::from(ms))).unwrap_or(u64::MAX);
                req.min(auth_cap_ms)
            }
            None => auth_cap_ms,
        };
        let effective_cap_ms = match max_lease_ttl_ms {
            Some(cap_ms) => Some(cap_ms),
            None if exp == u64::MAX => Some(DEFAULT_MAX_LEASE_TTL_MS),
            None => None,
        };
        if let Some(cap_ms) = effective_cap_ms {
            let server_cap_exp =
                u64::try_from(now_ms.saturating_add(u128::from(cap_ms))).unwrap_or(u64::MAX);
            exp = exp.min(server_cap_exp);
        }
        Ok((TurnTicketSubject::PrincipalLease(did), exp))
    }
}

/// Validate `ttl_ms > 0` and clamp against `max_reservation_ttl_ms`, rejecting a zero server cap.
fn clamp_nonzero_reservation_ttl(ttl_ms: u64, max_reservation_ttl_ms: Option<u64>) -> Result<u64> {
    if ttl_ms == 0 {
        return Err(Error::InvalidMessage(
            "TURN reservation ttl_ms must be non-zero".to_string(),
        ));
    }
    let clamped = max_reservation_ttl_ms.map_or(ttl_ms, |cap| ttl_ms.min(cap));
    if clamped == 0 {
        return Err(Error::InvalidMessage(
            "TURN server reservation TTL cap is zero".to_string(),
        ));
    }
    Ok(clamped)
}

/// Resolve an unlinkable anonymous reservation intent against `max_reservation_ttl_ms`.
fn resolve_anonymous_reservation(
    ttl_ms: u64,
    max_reservation_ttl_ms: Option<u64>,
    now_ms: u128,
) -> Result<(TurnTicketSubject, u64)> {
    let clamped = clamp_nonzero_reservation_ttl(ttl_ms, max_reservation_ttl_ms)?;
    let exp = u64::try_from(now_ms.saturating_add(u128::from(clamped))).unwrap_or(u64::MAX);
    Ok((TurnTicketSubject::AnonymousReservation, exp))
}

impl TurnTicketMinter for TurnTicketAuthority {
    fn mint_turn_ticket(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        request: &TurnTicketControlRequest,
    ) -> Result<IssuedTurnTicket> {
        if server_kem_pubkey != self.server_kem_pubkey() {
            return Err(Error::Crypto(
                rings_core::crypto::error::CryptoError::InvalidPublicKey,
            ));
        }
        if request.intent.requires_reservation() {
            return Err(Error::InvalidMessage(
                "TurnTicketMinter only issues PrincipalLease tickets; use TurnServer::issue_control_ticket for single-use reservations"
                    .to_string(),
            ));
        }
        let (issued, _) =
            self.issue_with_policy_at(request, |_| true, None, self.clock.now_ms())?;
        Ok(issued)
    }
}
