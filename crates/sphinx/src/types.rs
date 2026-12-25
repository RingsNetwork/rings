//! Shared Sphinx hop, process-epoch, and replay-nonce types.

use std::sync::Arc;
use std::sync::RwLock;

use rings_crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_crypto::types::PublicKey;
use rings_identity::did::Did;
use serde::Deserialize;
use serde::Serialize;

/// Process epoch `e_n` of one node process (#834 D2), drawn afresh at every process start.
///
/// Every symbol a process registers carries its `e_n`: `relay` in the online-node capabilities and
/// every other symbol in its signed descriptor, so a process registers exactly one epoch,
///
/// ```text
/// ∀ f ∈ Σ_n.  epoch(f) = e_n,
/// ```
///
/// and a layer sealed for an earlier process of the same node names an epoch no current
/// registration carries.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct OnionProcessEpoch([u8; 16]);

impl OnionProcessEpoch {
    /// Build a process epoch from explicit bytes.
    pub const fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Return the epoch bytes, the `e` field of the uniform layer (#834 D6″).
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Draw a fresh process epoch from an explicit cryptographic RNG.
    pub fn from_rng(rng: &mut impl rand::RngCore) -> Self {
        let mut bytes = [0_u8; 16];
        rng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Draw a fresh process epoch for one process lifetime.
    pub fn random() -> Self {
        Self::from_rng(&mut rings_identity::utils::SystemEntropy)
    }
}

/// The current process epoch `e_n` of this node, shared by the onion admission state, which
/// renews it, and the registrations, which publish it at every heartbeat (#834 D2, L9).
///
/// Law: the epoch changes only by `renew`, to an epoch drawn independently and
/// uniformly, when admission detects a clock rollback beyond `X₀`; every registration published
/// after the renewal names the new epoch, and every layer sealed for the old one is rejected.
#[derive(Clone, Debug)]
pub struct OnionProcessEpochCell(Arc<RwLock<OnionProcessEpoch>>);

impl OnionProcessEpochCell {
    /// A cell holding `epoch`, the epoch drawn at process start.
    pub fn new(epoch: OnionProcessEpoch) -> Self {
        Self(Arc::new(RwLock::new(epoch)))
    }

    /// The current epoch.
    pub fn get(&self) -> OnionProcessEpoch {
        self.0
            .read()
            .map_or_else(|poisoned| *poisoned.into_inner(), |epoch| *epoch)
    }

    /// Replace the current epoch by `epoch`, after an admission reset.
    pub fn renew(&self, epoch: OnionProcessEpoch) {
        match self.0.write() {
            Ok(mut current) => *current = epoch,
            Err(poisoned) => *poisoned.into_inner() = epoch,
        }
    }
}

/// The replay nonce `ν` of one layer, admitted at most once per expiry (#834 L9, D6″).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct OnionReplayNonce(pub [u8; 16]);

impl OnionReplayNonce {
    /// Build a nonce from its bytes.
    pub const fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Return the nonce bytes, the `ν` field of the uniform layer.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

/// One hop selected for an onion loop: a node process registering a symbol.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnionRouteHop {
    /// Hop DID.
    pub did: Did,
    /// Hop session signing public key.
    pub delegatee_public_key: PublicKey<33>,
    /// Hop ephemeral post-quantum hybrid KEM public key (`1,217` bytes) for KEM-Sphinx routing (#1404).
    pub kem_public_key: Secp256k1MlKem768PublicKey,
    /// Process epoch `e_n` of the hop's registration (#834 D2).
    pub process_epoch: OnionProcessEpoch,
}

impl OnionRouteHop {
    /// Build a route hop from its DID, session public key, hybrid KEM public key, and process epoch.
    pub const fn new(
        did: Did,
        delegatee_public_key: PublicKey<33>,
        kem_public_key: Secp256k1MlKem768PublicKey,
        process_epoch: OnionProcessEpoch,
    ) -> Self {
        Self {
            did,
            delegatee_public_key,
            kem_public_key,
            process_epoch,
        }
    }
}
