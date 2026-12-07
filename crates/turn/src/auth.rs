//! TURN admission policies and symmetric AEAD ticket authentication handler (#1403).

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::dht::Did;
use rings_core::utils::SharedClock;
use rings_core::utils::SystemClock;
use turn::auth::generate_auth_key;
use turn::auth::AuthHandler;

use crate::credentials::encode_turn_credential_secret;
use crate::credentials::IssuedTurnTicket;
use crate::credentials::StatelessTurnTicket;
use crate::credentials::TurnClientSigner;
use crate::credentials::TurnCredentials;
use crate::credentials::TurnTicketAuthority;
use crate::credentials::TurnTicketControlRequest;
use crate::credentials::TurnTicketKeyring;
use crate::credentials::TurnTicketMinter;
use crate::credentials::TurnTicketSubject;
use crate::credentials::VerifiedTurnAuth;
use crate::error::Result;
use crate::error::TurnError;

/// Admission policy controlling which verified Rings [`Did`] principals may mint authenticated
/// tickets and allocate TURN relays.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TurnAdmissionPolicy {
    /// Admit any cryptographically valid Rings delegation or direct account signature.
    #[default]
    AllowAnyDelegation,
    /// Admit only principals whose [`Did`] appears in the allowlist.
    Allowlist(BTreeSet<Did>),
}

impl TurnAdmissionPolicy {
    /// Construct an allowlist policy from an iterator of allowed [`Did`]s.
    pub fn allowlist(dids: impl IntoIterator<Item = Did>) -> Self {
        Self::Allowlist(dids.into_iter().collect())
    }

    /// Return whether `did` is permitted by this policy.
    pub fn is_admitted(&self, did: Did) -> bool {
        match self {
            Self::AllowAnyDelegation => true,
            Self::Allowlist(allowed) => allowed.contains(&did),
        }
    }
}

/// Stateless symmetric-AEAD [`AuthHandler`] paired with a control-plane [`TurnTicketAuthority`] (#1403).
///
/// - **Control plane**: [`Self::issue_ticket`] and [`TurnTicketMinter`] verify client PQ/account
///   proofs, enforce [`TurnAdmissionPolicy`], decapsulate `Secp256k1MlKem768`, and seal a 90-byte
///   [`StatelessTurnTicket`].
/// - **Data/STUN plane**: [`Self::authenticate`] opens [`StatelessTurnTicket`] in $O(1)$ symmetric
///   `ChaCha20-Poly1305` time with zero public-key operations, zero classical ECDH, and zero
///   per-client password storage.
#[derive(Debug)]
pub struct DelegationAuthHandler {
    /// Admission policy governing authenticated principal DIDs.
    policy: TurnAdmissionPolicy,
    /// Control-plane PQ KEM decapsulator and symmetric AEAD ticket keyring.
    authority: TurnTicketAuthority,
    /// Shared clock used to validate delegation windows and ticket expiration.
    clock: SharedClock,
}

impl Default for DelegationAuthHandler {
    fn default() -> Self {
        Self::new(TurnAdmissionPolicy::default())
    }
}

impl DelegationAuthHandler {
    /// Create a [`DelegationAuthHandler`] with `policy`, fresh random keys, and the system clock.
    pub fn new(policy: TurnAdmissionPolicy) -> Self {
        Self::with_clock(policy, Arc::new(SystemClock))
    }

    /// Create a [`DelegationAuthHandler`] with `policy`, fresh random keys, and an explicit `clock`.
    pub fn with_clock(policy: TurnAdmissionPolicy, clock: SharedClock) -> Self {
        Self::with_authority_and_clock(policy, TurnTicketAuthority::random(), clock)
    }

    /// Create a [`DelegationAuthHandler`] from an explicit [`TurnTicketAuthority`] and `clock`.
    pub fn with_authority_and_clock(
        policy: TurnAdmissionPolicy,
        authority: TurnTicketAuthority,
        clock: SharedClock,
    ) -> Self {
        Self {
            policy,
            authority: authority.with_time_source(Arc::clone(&clock)),
            clock,
        }
    }

    /// Create a [`DelegationAuthHandler`] from explicit `server_kem_key`, `keyring`, and `clock`.
    pub fn with_keys_and_clock(
        policy: TurnAdmissionPolicy,
        server_kem_key: Secp256k1MlKem768SecretKey,
        keyring: TurnTicketKeyring,
        clock: SharedClock,
    ) -> Result<Self> {
        let authority = TurnTicketAuthority::new(server_kem_key, keyring)?;
        Ok(Self::with_authority_and_clock(policy, authority, clock))
    }

    /// Configure an upper bound in milliseconds applied to issued `PrincipalLease` tickets.
    pub fn with_max_lease_ttl_ms(mut self, max_lease_ttl_ms: Option<u64>) -> Self {
        self.authority = self.authority.with_max_lease_ttl_ms(max_lease_ttl_ms);
        self
    }

    /// Return the configured [`TurnAdmissionPolicy`].
    pub const fn policy(&self) -> &TurnAdmissionPolicy {
        &self.policy
    }

    /// Borrow the underlying [`TurnTicketAuthority`].
    pub const fn authority(&self) -> &TurnTicketAuthority {
        &self.authority
    }

    /// Borrow the server's `Secp256k1MlKem768PublicKey` (`1,217` bytes).
    pub fn server_kem_pubkey(&self) -> &Secp256k1MlKem768PublicKey {
        self.authority.server_kem_pubkey()
    }

    /// Install a pinned operator key, failing if its ID still protects tickets or allocations.
    pub fn rotate_ticket_key(&self, next_key_id: u8, next_key: [u8; 32]) -> Result<()> {
        Ok(self
            .authority
            .rotate_ticket_key_at(next_key_id, next_key, self.clock.now_ms())?)
    }

    /// Generate a local rotation key using the same clock as issuance and authentication.
    pub(crate) fn rotate_generated_ticket_key(&self) -> Result<u8> {
        Ok(self
            .authority
            .rotate_generated_ticket_key_at(self.clock.now_ms())?)
    }

    /// Validate a control-plane [`TurnTicketControlRequest`] against `self.policy` at `now_ms`,
    /// decapsulate `kem_capsule`, and seal a [`StatelessTurnTicket`].
    pub fn issue_ticket_at(
        &self,
        request: &TurnTicketControlRequest,
        max_reservation_ttl_ms: Option<u64>,
        now_ms: u128,
    ) -> Result<(IssuedTurnTicket, TurnTicketSubject)> {
        let mut rejected_did: Option<Did> = None;
        let res = self.authority.issue_with_policy_at(
            request,
            |did| {
                if self.policy.is_admitted(did) {
                    true
                } else {
                    rejected_did = Some(did);
                    false
                }
            },
            max_reservation_ttl_ms,
            now_ms,
        );
        match res {
            Ok(pair) => Ok(pair),
            Err(_) if rejected_did.is_some() => Err(TurnError::DelegatorNotAdmitted(
                rejected_did.unwrap_or_default(),
            )),
            Err(err) => Err(TurnError::Core(err)),
        }
    }

    /// Validate a control-plane [`TurnTicketControlRequest`] against `self.policy` and `self.clock`,
    /// decapsulate `kem_capsule`, and seal a [`StatelessTurnTicket`].
    pub fn issue_ticket(
        &self,
        request: &TurnTicketControlRequest,
        max_reservation_ttl_ms: Option<u64>,
    ) -> Result<(IssuedTurnTicket, TurnTicketSubject)> {
        self.issue_ticket_at(request, max_reservation_ttl_ms, self.clock.now_ms())
    }

    /// Mint ready-to-use lease [`TurnCredentials`] for `signer` under `self.policy` and `self.clock`.
    pub fn issue_lease_credentials(
        &self,
        signer: &dyn TurnClientSigner,
        ttl_ms: Option<u64>,
    ) -> Result<TurnCredentials> {
        let (pending, request) = signer.prepare_turn_lease(self.server_kem_pubkey(), ttl_ms)?;
        let (issued, _) = self.issue_ticket(&request, None)?;
        Ok(pending.into_turn_credentials(&issued)?)
    }

    /// Verify a TURN `username` and `realm` at the handler's current clock instant and compute
    /// the 16-byte RFC 5389 `MESSAGE-INTEGRITY` key.
    pub fn verify_and_derive_key(
        &self,
        username: &str,
        realm: &str,
    ) -> Result<(VerifiedTurnAuth, Vec<u8>)> {
        self.authenticate(username, realm, None)
    }

    /// Symmetrically open and authenticate a [`StatelessTurnTicket`] STUN `username` against
    /// `self.policy` and `self.clock` in $O(1)$ CPU time, optionally enforcing an established
    /// allocation owner `expected_owner`.
    pub fn authenticate(
        &self,
        username: &str,
        realm: &str,
        expected_owner: Option<&str>,
    ) -> Result<(VerifiedTurnAuth, Vec<u8>)> {
        let established_allocation = match expected_owner {
            Some(owner) if owner == username => true,
            Some(_) => return Err(TurnError::AllocationOwnerMismatch),
            None => false,
        };
        let ticket = StatelessTurnTicket::from_stun_username(username)?;
        let (claims, key_lease) = self.authority.open_ticket_with_lease(&ticket)?;
        let now_ms = self.clock.now_ms();
        if !established_allocation && claims.is_expired_at(now_ms) {
            return Err(TurnError::Core(rings_core::error::Error::DelegationExpired));
        }
        if let Some(did) = claims.subject.did() {
            if !self.policy.is_admitted(did) {
                return Err(TurnError::DelegatorNotAdmitted(did));
            }
        }
        let credential = encode_turn_credential_secret(&claims.credential_secret)?;
        let key = generate_auth_key(username, realm, &credential);
        Ok((
            VerifiedTurnAuth {
                key_lease,
                session_id: claims.session_id,
                subject: claims.subject,
                expires_at_ms: claims.expires_at_ms,
                credential,
            },
            key,
        ))
    }
}

impl TurnTicketMinter for DelegationAuthHandler {
    fn mint_turn_ticket(
        &self,
        server_kem_pubkey: &Secp256k1MlKem768PublicKey,
        request: &TurnTicketControlRequest,
    ) -> rings_core::error::Result<IssuedTurnTicket> {
        if server_kem_pubkey != self.server_kem_pubkey() {
            return Err(rings_core::error::Error::Crypto(
                rings_core::crypto::error::CryptoError::InvalidPublicKey,
            ));
        }
        if request.intent.requires_reservation() {
            return Err(rings_core::error::Error::InvalidMessage(
                "TurnTicketMinter only issues PrincipalLease tickets; use TurnServer::issue_control_ticket for single-use reservations"
                    .to_string(),
            ));
        }
        let (issued, _) = self.issue_ticket(request, None).map_err(|err| match err {
            TurnError::Core(core_err) => core_err,
            other => rings_core::error::Error::InvalidMessage(other.to_string()),
        })?;
        Ok(issued)
    }
}

impl AuthHandler for DelegationAuthHandler {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        src_addr: SocketAddr,
    ) -> std::result::Result<Vec<u8>, turn::Error> {
        match self.authenticate(username, realm, None) {
            Ok((verified, key)) => {
                match verified.subject {
                    TurnTicketSubject::AnonymousReservation => {
                        tracing::debug!(
                            %src_addr,
                            %realm,
                            "admitted TURN request via unlinkable anonymous StatelessTurnTicket"
                        );
                    }
                    TurnTicketSubject::PrincipalReservation(did)
                    | TurnTicketSubject::PrincipalLease(did) => {
                        tracing::debug!(
                            %did,
                            %src_addr,
                            %realm,
                            "admitted TURN request via principal StatelessTurnTicket"
                        );
                    }
                }
                Ok(key)
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    %src_addr,
                    %realm,
                    "rejected TURN request authentication"
                );
                Err(turn::Error::ErrNoSuchUser)
            }
        }
    }
}
