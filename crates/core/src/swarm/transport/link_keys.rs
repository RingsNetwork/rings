//! Per-generation ephemeral `Secp256k1MlKem768` handshake offers and active [`LinkSessionKeys`]
//! side tables owned by [`SwarmTransport`](super::SwarmTransport) (`#928`, `#1402`).
//!
//! Architectural invariant (`stateright` orthogonality): [`super::pending::Handshake`] and
//! [`super::pending::ConnectionLifecycleRegistry`] derive `Eq + Hash` in test builds for
//! finite-state model checking (`test_model_check`, `test_lifecycle_model`). Ephemeral KEM secret
//! material and AEAD/MAC session state therefore live in this dedicated leaf side-table keyed by
//! [`PendingConnectionAttempt`], scrubbed whenever a generation yields, cancels, expires, or
//! retires. Cryptographic preparation runs outside the lifecycle boundary; every insertion
//! rechecks generation ownership and commits under the same boundary as retirement.

#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::RwLock;

use super::PendingConnectionAttempt;
use super::SwarmTransport;
use crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use crate::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::ConnectLinkKem;
use crate::message::ConnectNode;
use crate::swarm::link_crypto::LinkSessionKeys;

/// Ephemeral hybrid KEM keypair retained by an initiator generation between step `0`
/// (`ConnectLinkKem::Offer`) and step `1` (`ConnectLinkKem::Answer`).
pub(super) struct PendingLinkKemOffer {
    /// Ephemeral decapsulation key, consumed and zeroized as soon as step `1` completes or fails.
    pub(super) secret: Secp256k1MlKem768SecretKey,
    /// Public key sent in `ConnectLinkKem::Offer` (retained so crossing-offer counter-offers replay
    /// the exact public key of the generation).
    pub(super) public: Secp256k1MlKem768PublicKey,
}

/// Synchronized leaf side-table mapping connection generations to their pending KEM offers,
/// keyed-link markers, and established [`LinkSessionKeys`].
#[derive(Default)]
pub(crate) struct LinkKeyStore {
    /// Initiator ephemeral KEM offers awaiting step-`1` responder encapsulation.
    offers: Mutex<BTreeMap<PendingConnectionAttempt, PendingLinkKemOffer>>,
    /// Connection generations that negotiated a multi-step KEM handshake and must fail closed
    /// (never fall back to plaintext) whenever their session keys are absent.
    keyed_attempts: RwLock<BTreeSet<PendingConnectionAttempt>>,
    /// Established directional AEAD + hop-MAC session keys per connection generation.
    sessions: RwLock<BTreeMap<PendingConnectionAttempt, Arc<LinkSessionKeys>>>,
}

impl LinkKeyStore {
    /// Create an empty [`LinkKeyStore`].
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record the ephemeral KEM offer generated for initiator `attempt`.
    fn insert_offer(&self, attempt: PendingConnectionAttempt, offer: PendingLinkKemOffer) {
        self.offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(attempt, offer);
    }

    /// Clone the ephemeral KEM public key recorded for `attempt` (used when re-emitting a
    /// prevailing crossing `CounterOffer`).
    pub(super) fn offer_public_key(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Option<Secp256k1MlKem768PublicKey> {
        self.offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&attempt)
            .map(|entry| entry.public.clone())
    }

    /// Consume and remove the ephemeral KEM offer for `attempt` upon step-`1` answer arrival.
    pub(super) fn take_offer(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Option<PendingLinkKemOffer> {
        self.offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&attempt)
    }

    /// Mark `attempt` as requiring link-layer encryption (fail-closed if session keys are absent).
    fn mark_keyed(&self, attempt: PendingConnectionAttempt) {
        self.keyed_attempts
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(attempt);
    }

    /// Return whether `attempt` entered a keyed KEM handshake and therefore requires link
    /// encryption on both send and receive paths.
    pub(crate) fn is_keyed(&self, attempt: PendingConnectionAttempt) -> bool {
        self.keyed_attempts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&attempt)
    }

    /// Install established [`LinkSessionKeys`] for `attempt`.
    fn insert_session(&self, attempt: PendingConnectionAttempt, keys: Arc<LinkSessionKeys>) {
        self.sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(attempt, keys);
    }

    /// Look up the established [`LinkSessionKeys`] for `attempt`, if keyed.
    pub(crate) fn session(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Option<Arc<LinkSessionKeys>> {
        self.sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&attempt)
            .cloned()
    }

    /// Remove only the installed session keys for `attempt`, keeping its keyed-attempt marker
    /// intact to witness fail-closed rejection in unit tests.
    #[cfg(all(test, feature = "dummy"))]
    pub(crate) fn remove_session_for_test(&self, attempt: PendingConnectionAttempt) {
        self.sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&attempt);
    }

    /// Scrub any pending KEM offer, keyed-attempt marker, and established session keys for
    /// `attempt` (zeroizing secret material once the last reference drops).
    pub(crate) fn remove_attempt(&self, attempt: PendingConnectionAttempt) {
        self.offers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&attempt);
        self.keyed_attempts
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&attempt);
        self.sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&attempt);
    }
}

impl SwarmTransport {
    /// Commit prepared key material only while `attempt` still owns its lifecycle record.
    ///
    /// Invariant: every stored key belongs to a current connection generation. The lifecycle
    /// boundary serializes this ownership check and insertion with every retirement's removal;
    /// cryptographic work must finish before entering this short commit boundary.
    fn install_link_keys(
        &self,
        attempt: PendingConnectionAttempt,
        install: impl FnOnce(&LinkKeyStore),
    ) -> Result<()> {
        let installed = self.with_connection_lifecycle(|| {
            if !self.is_current_connection_attempt(attempt)? {
                return Ok(false);
            }
            install(&self.link_keys);
            Ok(true)
        })?;
        if installed {
            Ok(())
        } else {
            // `lost_slot` takes the lifecycle boundary itself, after the commit guard drops.
            Err(self.lost_slot(attempt)?)
        }
    }

    /// Sample and store a fresh ephemeral `Secp256k1MlKem768` offer for initiator `attempt`,
    /// returning its public key for `ConnectNode::initial_offer`.
    pub(super) fn prepare_initial_link_kem_offer(
        &self,
        attempt: PendingConnectionAttempt,
    ) -> Result<Secp256k1MlKem768PublicKey> {
        let (secret, public) = self.rng.with_rng(|rng| {
            let sk = Secp256k1MlKem768SecretKey::random_with_rng(rng)?;
            sk.public_key().map(|pk| (sk, pk))
        })?;
        self.install_link_keys(attempt, |store| {
            store.mark_keyed(attempt);
            store.insert_offer(attempt, PendingLinkKemOffer {
                secret,
                public: public.clone(),
            });
        })?;
        Ok(public)
    }

    /// Reconstruct the `ConnectLinkKem` of `attempt` when re-emitting a prevailing crossing
    /// `CounterOffer`.
    pub(super) fn counter_offer_link_kem(
        &self,
        attempt: PendingConnectionAttempt,
        final_step: bool,
    ) -> Result<ConnectLinkKem> {
        if final_step {
            return Ok(ConnectLinkKem::None);
        }
        let pk = self.link_keys.offer_public_key(attempt).ok_or_else(|| {
            Error::InvalidMessage(
                "prevailing initial offer missing cached ConnectLinkKem::Offer".to_owned(),
            )
        })?;
        Ok(ConnectLinkKem::Offer(pk))
    }

    /// Responder-side 1-RTT KEM encapsulation: encapsulate `offer_msg.link_kem` under
    /// `(network_id, peer, local_did)`, install `LinkSessionKeys` on `attempt` before running
    /// `handshake_step`, and return the outbound [`ConnectLinkKem`] for step `1`.
    pub(super) fn encapsulate_responder_link_kem(
        &self,
        attempt: PendingConnectionAttempt,
        peer: Did,
        offer_msg: &ConnectNode,
    ) -> Result<ConnectLinkKem> {
        offer_msg.validate_link_kem()?;
        match &offer_msg.link_kem {
            ConnectLinkKem::Offer(peer_pk) => {
                let (answer, keys) = self.rng.with_rng(|rng| {
                    LinkSessionKeys::responder_encapsulate(
                        self.network_id,
                        peer,
                        self.dht.did,
                        peer_pk,
                        rng,
                    )
                })?;
                self.install_link_keys(attempt, |store| {
                    store.mark_keyed(attempt);
                    store.insert_session(attempt, Arc::new(keys));
                })?;
                Ok(ConnectLinkKem::Answer(answer))
            }
            ConnectLinkKem::None => Ok(ConnectLinkKem::None),
            ConnectLinkKem::Answer(_) => Err(Error::InvalidMessage(
                "initial connection offer cannot carry ConnectLinkKem::Answer".to_owned(),
            )),
        }
    }

    /// Initiator-side 1-RTT KEM decapsulation: on `step_index == 1`, consume and zeroize
    /// `attempt`'s ephemeral decapsulation key, decapsulate `answer_msg.link_kem`, and install
    /// `LinkSessionKeys` on `attempt` before running `handshake_step`.
    pub(super) fn decapsulate_initiator_link_kem(
        &self,
        attempt: PendingConnectionAttempt,
        peer: Did,
        answer_msg: &ConnectNode,
    ) -> Result<()> {
        answer_msg.validate_link_kem()?;
        if answer_msg.step.step_index() != 1 {
            return Ok(());
        }
        let ConnectLinkKem::Answer(ref answer) = answer_msg.link_kem else {
            return Err(Error::InvalidMessage(
                "step-1 ConnectNode answer missing ConnectLinkKem::Answer".to_owned(),
            ));
        };
        let offer = self.link_keys.take_offer(attempt).ok_or_else(|| {
            Error::InvalidMessage(
                "initiator step-1 answer has no pending ConnectLinkKem::Offer".to_owned(),
            )
        })?;
        let keys = LinkSessionKeys::initiator_decapsulate(
            self.network_id,
            self.dht.did,
            peer,
            &offer.secret,
            answer,
        )?;
        self.install_link_keys(attempt, |store| {
            store.insert_session(attempt, Arc::new(keys));
        })
    }

    /// Test-only helper: complete `attempt`'s pending initiator KEM offer with a synthetic
    /// responder encapsulation and install the resulting [`LinkSessionKeys`] so direct-activation
    /// lifecycle tests exercise the real fail-closed link-encryption path.
    #[cfg(all(test, feature = "dummy"))]
    pub(super) fn install_synthetic_link_keys_for_test(
        &self,
        attempt: PendingConnectionAttempt,
        peer: Did,
    ) -> Result<()> {
        let offer = self.link_keys.take_offer(attempt).ok_or_else(|| {
            Error::InvalidMessage("synthetic link-key setup requires a pending offer".to_owned())
        })?;
        let (answer, _responder_keys) = self.rng.with_rng(|rng| {
            LinkSessionKeys::responder_encapsulate(
                self.network_id,
                self.dht.did,
                peer,
                &offer.public,
                rng,
            )
        })?;
        let initiator_keys = LinkSessionKeys::initiator_decapsulate(
            self.network_id,
            self.dht.did,
            peer,
            &offer.secret,
            &answer,
        )?;
        self.install_link_keys(attempt, |store| {
            store.insert_session(attempt, Arc::new(initiator_keys));
        })
    }
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod tests;
