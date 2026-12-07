//! The signing horizon of a node's own delegation: until when the process can send anything
//! (#1063, #1153).
//!
//! A node signs every frame it sends with its own delegation, whose expiry is `e`. From
//! `h = e − Δ` on, the sender refuses every frame that carries it ([`signing_horizon_ms`]), so
//! without a renewal the node is mute from `h` on:
//!
//! ```text
//!   Signing ──(t ≥ h − lead)──▶ Expiring ──(t ≥ h)──▶ Mute      (Mute is absorbing)
//!                                  │
//!                        renew(h' > h)
//!                                  ▼
//!                               Signing
//! ```
//!
//! Laws (#1153):
//! - **Monotone horizon**: After a successful renewal, `h' > h`. A renewal never shortens the
//!   horizon.
//! - **No unsigned gap**: At every instant in `[renewal, e)`, the node holds some key whose
//!   delegation verifies, and retains the previous key until `e` so envelopes sealed to it before
//!   peers observe the republished descriptors still open.
//! - **Fallback**: No delegator key, or a failed mint, gives the #1063 behaviour (warn at
//!   `h − lead` and exit at `h`).
//!
//! This module classifies instants and guards in-memory key rotation ([`SessionKeyRing`]); the
//! process shell (`native::horizon`) drives renewal and exit.

use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::RwLock;

use rand::RngCore;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::delegation::DelegateeKey;
use rings_core::delegation::Delegation;
use rings_core::swarm::signing_horizon_ms;
#[cfg(test)]
use rings_core::utils::SystemEntropy;

use crate::error::Error;
use crate::error::Result;

/// How long before its horizon a node starts warning that it will go mute: one day, so an
/// operator can rotate the delegation before the process ends.
pub const SIGNING_HORIZON_LEAD_MS: u128 = 24 * 60 * 60 * 1000;

/// Maximum grace window (`10` minutes, `DEFAULT_TTL_MS`) during which a retired onion KEM
/// decapsulation key stays eligible for `OnionHeader::peel` while descriptor republication,
/// client route refresh, and pre-rotation SURBs drain across peers (#1404, #1410).
pub(crate) const ONION_KEM_ROTATION_GRACE_MS: u128 = 10 * 60 * 1000;

/// What a node can do at one instant, by its own delegation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SigningState {
    /// Frames leave, and the horizon is `remaining_ms` away, more than
    /// [`SIGNING_HORIZON_LEAD_MS`].
    Signing {
        /// Time left until the horizon.
        remaining_ms: u128,
    },
    /// Frames leave, but the horizon is `remaining_ms` away, within the lead.
    Expiring {
        /// Time left until the horizon.
        remaining_ms: u128,
    },
    /// Past the horizon: every frame is refused until the process restarts.
    Mute,
}

/// The signing horizon `h = e − Δ` of a node's own delegation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DelegationHorizon {
    /// The delegation's expiry `e`.
    expires_at_ms: u128,
    /// `h = e − Δ`.
    horizon_ms: u128,
}

impl DelegationHorizon {
    /// The horizon of `delegation`.
    pub fn of(delegation: &Delegation) -> Self {
        Self::expiring_at(delegation.expires_at_ms())
    }

    /// The horizon of a delegation that expires at `expires_at_ms`.
    pub const fn expiring_at(expires_at_ms: u128) -> Self {
        Self {
            expires_at_ms,
            horizon_ms: signing_horizon_ms(expires_at_ms),
        }
    }

    /// The delegation's expiry `e`.
    pub const fn expires_at_ms(self) -> u128 {
        self.expires_at_ms
    }

    /// `h`: the first instant at which the node can send nothing.
    pub const fn horizon_ms(self) -> u128 {
        self.horizon_ms
    }

    /// Whether the node can still send at `now_ms`: `now < h`.
    pub const fn signs_at(self, now_ms: u128) -> bool {
        now_ms < self.horizon_ms
    }

    /// A process may start at `now_ms` only while it can still send: a delegation with less
    /// than `Δ` left would make it mute from its first frame.
    ///
    /// # Errors
    ///
    /// [`Error::DelegationHorizonReached`] at or past the horizon.
    pub const fn admitted_at(self, now_ms: u128) -> Result<()> {
        if self.signs_at(now_ms) {
            Ok(())
        } else {
            Err(self.reached())
        }
    }

    /// The error of a node at or past this horizon.
    pub const fn reached(self) -> Error {
        Error::DelegationHorizonReached {
            expires_at_ms: self.expires_at_ms,
            horizon_ms: self.horizon_ms,
        }
    }

    /// The state at `now_ms` (module diagram). Law: `state_at(t) = Mute ⇔ ¬signs_at(t)`, and the
    /// state never goes back along the diagram as `t` grows.
    pub const fn state_at(self, now_ms: u128) -> SigningState {
        if !self.signs_at(now_ms) {
            return SigningState::Mute;
        }
        let remaining_ms = self.horizon_ms - now_ms;
        if remaining_ms <= SIGNING_HORIZON_LEAD_MS {
            SigningState::Expiring { remaining_ms }
        } else {
            SigningState::Signing { remaining_ms }
        }
    }

    /// The earliest instant at which in-process renewal is due for a delegation stamped at
    /// `created_at_ms`: `max(h − lead, c + ⌊(h − c) / 2⌋)`.
    ///
    /// Law (**Renewal instant**): For every delegation with `c < h`, `renew_at_ms(c) ∈ [c, h)`,
    /// and when `h − c ≥ 2`, `renew_at_ms(c) > c` so minting a replacement with the same TTL at
    /// `t ≥ renew_at_ms(c)` strictly advances the horizon (`h' > h`).
    pub const fn renew_at_ms(self, created_at_ms: u128) -> u128 {
        let lead_start = self.horizon_ms.saturating_sub(SIGNING_HORIZON_LEAD_MS);
        let half_life =
            created_at_ms.saturating_add(self.horizon_ms.saturating_sub(created_at_ms) / 2);
        if lead_start >= half_life {
            lead_start
        } else {
            half_life
        }
    }
}

/// Pure Kleisli validation of a candidate [`DelegateeKey`] against `current` at `now_ms`.
///
/// Separates all cryptographic and horizon-order invariants from key-file I/O and lock mutation:
/// - **Same delegator**: `next.delegator_did() == current.delegator_did()`.
/// - **No unsigned gap**: `next`'s delegation verifies at `now_ms` and `now_ms < h'`.
/// - **Monotone horizon**: `h' > h`. A renewal never shortens the signing horizon.
fn validate_delegation_renewal(
    current: &DelegateeKey,
    next: DelegateeKey,
    now_ms: u128,
) -> Result<(DelegateeKey, DelegationHorizon)> {
    (next.delegator_did() == current.delegator_did())
        .then_some(())
        .ok_or_else(|| {
            Error::VerifyError(
                "renewed delegatee key delegator DID does not match node DID".to_string(),
            )
        })
        .and_then(|()| next.verify_at(now_ms).map_err(Error::CoreError))
        .and_then(|()| {
            let current_horizon = DelegationHorizon::of(&current.delegation());
            let next_horizon = DelegationHorizon::of(&next.delegation());
            next_horizon.admitted_at(now_ms).and_then(|()| {
                (next_horizon.horizon_ms() > current_horizon.horizon_ms())
                    .then_some((next, next_horizon))
                    .ok_or_else(|| current_horizon.reached())
            })
        })
}

/// Generate a fresh in-memory [`Secp256k1MlKem768SecretKey`] from `rng` without panicking.
fn generate_ephemeral_kem_key(
    mut rng: &mut (impl RngCore + rand::CryptoRng + ?Sized),
) -> Arc<Secp256k1MlKem768SecretKey> {
    loop {
        if let Ok(key) = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng) {
            return Arc::new(key);
        }
    }
}

/// Retired RAM-only onion KEM decapsulation key draining in-flight descriptors and SURBs for
/// [`ONION_KEM_ROTATION_GRACE_MS`] after rotation (#1404, #1410).
#[derive(Clone, Debug)]
struct RetiredOnionKem {
    /// Retired hybrid KEM secret key, zeroized once the last `Arc` drops.
    secret: Arc<Secp256k1MlKem768SecretKey>,
    /// Monotonic timestamp (`ms`) at which this KEM key was displaced.
    retired_at_ms: u128,
}

impl RetiredOnionKem {
    /// Whether `now_ms` still lies within [`ONION_KEM_ROTATION_GRACE_MS`] of `retired_at_ms`.
    const fn is_within_grace_at(&self, now_ms: u128) -> bool {
        now_ms.saturating_sub(self.retired_at_ms) <= ONION_KEM_ROTATION_GRACE_MS
    }
}

/// Mutable state behind [`SessionKeyRing`], factored into two orthogonal retention axes:
/// 1. `DelegateeKey` retention until delegation expiry `e` for async mail/E2E decryption, and
/// 2. RAM-only forward-secret onion KEM rotation with a guaranteed [`ONION_KEM_ROTATION_GRACE_MS`]
///    drain window and at most two live decapsulation keys by type construction (`|Rep| == |Spec|`).
#[derive(Debug)]
struct SessionKeyRingState {
    /// Active delegated session signing & mail key.
    current_delegatee: DelegateeKey,
    /// Unexpired distinct previous `DelegateeKey`s retained so mail sealed to a prior key opens.
    retained_delegatees: Vec<DelegateeKey>,
    /// Active ephemeral hybrid KEM key advertised in online-node and onion-exit descriptors.
    current_onion_kem: Arc<Secp256k1MlKem768SecretKey>,
    /// Single optional retired onion KEM key draining in-flight descriptors and SURBs.
    retired_onion_kem: Option<RetiredOnionKem>,
    /// Successful runtime rotations in this process lifetime.
    rotation_succeeded_total: u64,
    /// Failed runtime rotation attempts in this process lifetime.
    rotation_failed_total: u64,
}

/// Shared live session key and retained unexpired previous keys for a [`super::Processor`].
///
/// Enforces the **Monotone horizon** (`h' > h`), **No unsigned gap**, and **Grace-preserving
/// RAM-only forward-secret KEM rotation** laws across every clone of the processor (#1153, #1404,
/// #1410).
#[derive(Debug)]
pub(crate) struct SessionKeyRing {
    /// Synchronized active and retained session key state.
    state: RwLock<SessionKeyRingState>,
}

impl SessionKeyRing {
    /// Construct a key ring starting with `current` and a fresh KEM key drawn from [`SystemEntropy`].
    #[cfg(test)]
    pub(crate) fn new(current: DelegateeKey) -> Self {
        Self::new_with_rng(current, &mut SystemEntropy)
    }

    /// Construct a key ring starting with `current` and a fresh KEM key drawn from `rng`.
    pub(crate) fn new_with_rng(
        current: DelegateeKey,
        rng: &mut (impl RngCore + rand::CryptoRng),
    ) -> Self {
        let current_onion_kem = generate_ephemeral_kem_key(rng);
        Self {
            state: RwLock::new(SessionKeyRingState {
                current_delegatee: current,
                retained_delegatees: Vec::new(),
                current_onion_kem,
                retired_onion_kem: None,
                rotation_succeeded_total: 0,
                rotation_failed_total: 0,
            }),
        }
    }

    /// Return the active [`DelegateeKey`].
    pub(crate) fn current(&self) -> DelegateeKey {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .current_delegatee
            .clone()
    }

    /// Return the active [`Secp256k1MlKem768PublicKey`] advertised in descriptors (#1404).
    pub(crate) fn onion_kem_public_key(&self) -> Secp256k1MlKem768PublicKey {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .current_onion_kem
            .public_key_ref()
            .clone()
    }

    /// Return the [`DelegationHorizon`] of the active key.
    pub(crate) fn horizon(&self) -> DelegationHorizon {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        DelegationHorizon::of(&state.current_delegatee.delegation())
    }

    /// Return the active [`DelegateeKey`] followed by any retained previous keys that have not yet
    /// expired at `now_ms` (`t < e`) and carry a distinct [`Secp256k1MlKem768PublicKey`].
    pub(crate) fn decryption_keys_at(&self, now_ms: u128) -> Vec<DelegateeKey> {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let current_kem_pk = state.current_delegatee.kem_public_key_ref();
        std::iter::once(state.current_delegatee.clone())
            .chain(
                state
                    .retained_delegatees
                    .iter()
                    .rev()
                    .filter(|key| {
                        !key.delegation_ref().is_expired_at(now_ms)
                            && key.kem_public_key_ref() != current_kem_pk
                    })
                    .cloned(),
            )
            .collect()
    }

    /// Return the active [`Secp256k1MlKem768SecretKey`] plus at most one retired KEM key still
    /// within [`ONION_KEM_ROTATION_GRACE_MS`] at `now_ms`, lazily zeroizing any retired KEM secret
    /// whose grace window has elapsed (#1404, #1410).
    pub(crate) fn onion_kem_keys_at(&self, now_ms: u128) -> Vec<Arc<Secp256k1MlKem768SecretKey>> {
        let (keys, has_stale_kem) = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            let stale = state
                .retired_onion_kem
                .as_ref()
                .is_some_and(|retired| !retired.is_within_grace_at(now_ms));
            let live = std::iter::once(Arc::clone(&state.current_onion_kem))
                .chain(
                    state
                        .retired_onion_kem
                        .as_ref()
                        .filter(|retired| retired.is_within_grace_at(now_ms))
                        .map(|retired| Arc::clone(&retired.secret)),
                )
                .collect();
            (live, stale)
        };
        if has_stale_kem {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if state
                .retired_onion_kem
                .as_ref()
                .is_some_and(|retired| !retired.is_within_grace_at(now_ms))
            {
                state.retired_onion_kem = None;
            }
        }
        keys
    }

    /// Return `(rotation_succeeded_total, rotation_failed_total)`.
    pub(crate) fn rotation_counts(&self) -> (u64, u64) {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        (state.rotation_succeeded_total, state.rotation_failed_total)
    }

    /// Generate a fresh ephemeral onion KEM keypair from `rng`.
    ///
    /// Callers sharing a synchronized RNG should invoke this under a short lock scope and pass
    /// the resulting key into [`Self::renew_with_kem`] so renewal I/O never holds the RNG mutex.
    pub(crate) fn generate_onion_kem_key<R: RngCore + rand::CryptoRng + ?Sized>(
        rng: &mut R,
    ) -> Arc<Secp256k1MlKem768SecretKey> {
        generate_ephemeral_kem_key(rng)
    }

    /// Convenience wrapper over [`Self::renew_with_kem`] using [`SystemEntropy`].
    #[cfg(test)]
    pub(crate) fn renew_with<M, P>(
        &self,
        now_ms: u128,
        mint: M,
        persist: P,
    ) -> Result<(DelegateeKey, DelegationHorizon)>
    where
        M: FnOnce(&DelegateeKey) -> Result<DelegateeKey>,
        P: FnOnce(&DelegateeKey, &DelegateeKey) -> Result<()>,
    {
        let next_onion_kem = Self::generate_onion_kem_key(&mut SystemEntropy);
        self.renew_with_kem(now_ms, next_onion_kem, mint, persist)
    }

    /// Monadic `Result` Kleisli pipeline (`mint >=> validate_delegation_renewal >=> persist`) that
    /// installs `next` while rotating the in-memory [`Secp256k1MlKem768SecretKey`] to the
    /// pre-generated `next_onion_kem` iff no prior retired KEM key is still draining its
    /// [`ONION_KEM_ROTATION_GRACE_MS`] window; any error short-circuits and leaves `state`
    /// untouched.
    pub(crate) fn renew_with_kem<M, P>(
        &self,
        now_ms: u128,
        next_onion_kem: Arc<Secp256k1MlKem768SecretKey>,
        mint: M,
        persist: P,
    ) -> Result<(DelegateeKey, DelegationHorizon)>
    where
        M: FnOnce(&DelegateeKey) -> Result<DelegateeKey>,
        P: FnOnce(&DelegateeKey, &DelegateeKey) -> Result<()>,
    {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let outcome = mint(&state.current_delegatee)
            .and_then(|next| validate_delegation_renewal(&state.current_delegatee, next, now_ms))
            .and_then(|(next, next_horizon)| {
                persist(&state.current_delegatee, &next).map(|()| (next, next_horizon))
            });
        match outcome {
            Ok((next, next_horizon)) => {
                if state
                    .retired_onion_kem
                    .as_ref()
                    .is_some_and(|retired| !retired.is_within_grace_at(now_ms))
                {
                    state.retired_onion_kem = None;
                }
                if state.retired_onion_kem.is_none() {
                    let displaced_kem =
                        std::mem::replace(&mut state.current_onion_kem, next_onion_kem);
                    state.retired_onion_kem = Some(RetiredOnionKem {
                        secret: displaced_kem,
                        retired_at_ms: now_ms,
                    });
                }

                let next_kem_pk = next.kem_public_key_ref().clone();
                let previous_delegatee =
                    std::mem::replace(&mut state.current_delegatee, next.clone());
                let prev_kem_pk = previous_delegatee.kem_public_key_ref();
                state.retained_delegatees.retain(|key| {
                    !key.delegation_ref().is_expired_at(now_ms)
                        && key.kem_public_key_ref() != &next_kem_pk
                        && key.kem_public_key_ref() != prev_kem_pk
                });
                if !previous_delegatee.delegation_ref().is_expired_at(now_ms)
                    && prev_kem_pk != &next_kem_pk
                {
                    state.retained_delegatees.push(previous_delegatee);
                }
                state.rotation_succeeded_total = state.rotation_succeeded_total.saturating_add(1);
                Ok((next, next_horizon))
            }
            Err(error) => {
                state.rotation_failed_total = state.rotation_failed_total.saturating_add(1);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests;
