//! Forwarding-hop carrier proofs (`ForwarderProof` and `LinkMacProof`, `#1369` / `#1402`).

#![deny(missing_docs)]

use serde::Deserialize;
use serde::Serialize;

use crate::dht::Did;
use crate::message::protocols::is_proof_stamp_live_at;
use crate::message::protocols::MessageVerification;
use crate::swarm::link_crypto::LinkSessionKeys;
use crate::swarm::link_crypto::LINK_HOP_MAC_BYTES;

/// Pairwise link-scoped `16`-byte `HMAC-SHA256-128` forwarding-hop proof (`#928`, `#1402`).
///
/// Invariant: any deserialized or freshly resolved [`LinkMacProof`] starts with
/// `authenticated = None` and fails verification until `Self::authenticate` confirms `tag`
/// in constant time against the bound connection generation's `LinkSessionKeys`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LinkMacProof {
    /// Immediate upstream relay DID that emitted this hop proof.
    hop_did: Did,
    /// Time-to-live of this hop proof in milliseconds.
    ttl_ms: u64,
    /// Creation timestamp of this hop proof in Unix epoch milliseconds.
    ts_ms: u64,
    /// Truncated `16`-byte `HMAC-SHA256-128` tag over `(network_id, hop_did, ttl_ms, ts_ms, tx_signed_hash)`.
    tag: [u8; LINK_HOP_MAC_BYTES],
    /// Non-wire capability witness (`#[serde(skip)]`) populated exclusively by
    /// [`Self::authenticate`] for `(network_id, tx_signed_hash)`.
    #[serde(skip)]
    authenticated: Option<(u32, [u8; 32])>,
}

impl PartialEq for LinkMacProof {
    fn eq(&self, other: &Self) -> bool {
        self.hop_did == other.hop_did
            && self.ttl_ms == other.ttl_ms
            && self.ts_ms == other.ts_ms
            && self.tag == other.tag
    }
}

impl Eq for LinkMacProof {}

impl LinkMacProof {
    /// Construct an unauthenticated [`LinkMacProof`] decoded on the link from `hop_did`.
    pub(crate) const fn unauthenticated(
        hop_did: Did,
        ttl_ms: u64,
        ts_ms: u64,
        tag: [u8; LINK_HOP_MAC_BYTES],
    ) -> Self {
        Self {
            hop_did,
            ttl_ms,
            ts_ms,
            tag,
            authenticated: None,
        }
    }

    /// Upstream relay DID bound to this proof.
    pub const fn hop_did(&self) -> Did {
        self.hop_did
    }

    /// Proof time-to-live in milliseconds.
    pub const fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    /// Proof creation timestamp in Unix epoch milliseconds.
    pub const fn ts_ms(&self) -> u64 {
        self.ts_ms
    }

    /// Truncated `16`-byte `HMAC-SHA256-128` authentication tag.
    pub const fn tag(&self) -> &[u8; LINK_HOP_MAC_BYTES] {
        &self.tag
    }

    /// Whether `(ttl_ms, ts_ms)` is live at `now_ms`.
    pub const fn is_live_at(&self, now_ms: u128) -> bool {
        is_proof_stamp_live_at(self.ttl_ms, self.ts_ms, now_ms)
    }

    /// Verify `tag` in constant time against `keys` for `(network_id, tx_signed_hash)` and stamp
    /// the capability witness on success.
    pub(crate) fn authenticate(
        &mut self,
        network_id: u32,
        tx_signed_hash: &[u8; 32],
        keys: &LinkSessionKeys,
    ) -> bool {
        if keys.verify_hop_mac(
            network_id,
            self.hop_did,
            self.ttl_ms,
            self.ts_ms,
            tx_signed_hash,
            &self.tag,
        ) {
            self.authenticated = Some((network_id, *tx_signed_hash));
            true
        } else {
            self.authenticated = None;
            false
        }
    }

    /// Check that this proof is live at `at_ms` and carries a matching capability witness for
    /// `(network_id, tx_signed_hash)`.
    pub(crate) fn verify_authenticated_at(
        &self,
        network_id: u32,
        tx_signed_hash: &[u8; 32],
        at_ms: u128,
    ) -> bool {
        self.is_live_at(at_ms)
            && self.authenticated.is_some_and(|(auth_net, ref auth_hash)| {
                auth_net == network_id && auth_hash == tx_signed_hash
            })
    }
}

/// Forwarding-hop proof carried by a relayed [`crate::message::MessagePayload`] (`#1369`, `#1402`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ForwarderProof {
    /// Self-contained public delegatee signature (`PAYLOAD_DOMAIN_TAG`) with hop [`crate::delegation::Delegation`].
    Signature(MessageVerification),
    /// Keyed-link `16`-byte symmetric `HMAC-SHA256-128` hop proof with zero hop [`crate::delegation::Delegation`].
    LinkMac(LinkMacProof),
}

impl From<MessageVerification> for ForwarderProof {
    fn from(verification: MessageVerification) -> Self {
        Self::Signature(verification)
    }
}

impl ForwarderProof {
    /// DID of the forwarding relay that authored this hop proof.
    pub fn hop_signer(&self) -> Did {
        match self {
            Self::Signature(verification) => verification.delegation.delegator_did(),
            Self::LinkMac(mac) => mac.hop_did(),
        }
    }

    /// Proof time-to-live in milliseconds.
    pub const fn ttl_ms(&self) -> u64 {
        match self {
            Self::Signature(verification) => verification.ttl_ms,
            Self::LinkMac(mac) => mac.ttl_ms(),
        }
    }

    /// Proof creation timestamp in Unix epoch milliseconds.
    pub const fn ts_ms(&self) -> u64 {
        match self {
            Self::Signature(verification) => verification.ts_ms,
            Self::LinkMac(mac) => mac.ts_ms(),
        }
    }

    /// Whether this hop proof's `(ttl_ms, ts_ms)` window is live at `now_ms`.
    pub fn is_live_at(&self, now_ms: u128) -> bool {
        match self {
            Self::Signature(verification) => verification.is_live_at(now_ms),
            Self::LinkMac(mac) => mac.is_live_at(now_ms),
        }
    }

    /// Borrow the underlying [`MessageVerification`] if this is a public [`Self::Signature`] proof.
    pub const fn as_signature(&self) -> Option<&MessageVerification> {
        match self {
            Self::Signature(verification) => Some(verification),
            Self::LinkMac(_) => None,
        }
    }

    /// Mutably borrow the underlying [`MessageVerification`] if this is [`Self::Signature`].
    pub fn as_signature_mut(&mut self) -> Option<&mut MessageVerification> {
        match self {
            Self::Signature(verification) => Some(verification),
            Self::LinkMac(_) => None,
        }
    }
}

/// The delegation slot(s) of a payload: one slot (`OriginOnly`) when emitted by the origin
/// (`forwarder == None` or `LinkMac`), or two distinct slots (`Forwarded`) when re-signed by a
/// relay (`#1369`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PacketSlots<T> {
    /// Origin-emitted or MAC-forwarded packet: one delegation slot, belonging to the origin.
    OriginOnly(T),
    /// Public-signature relayed packet: distinct origin and current-hop slots.
    Forwarded {
        /// The slot of the transaction proof: the origin's session.
        origin: T,
        /// The slot of the forwarding proof: the current hop's session.
        hop: T,
    },
}

impl<T> PacketSlots<T> {
    /// The functor action: transform each slot in order (`origin`, then `hop` when `Forwarded`).
    pub(crate) fn map<U>(self, mut f: impl FnMut(T) -> U) -> PacketSlots<U> {
        match self {
            Self::OriginOnly(origin) => PacketSlots::OriginOnly(f(origin)),
            Self::Forwarded { origin, hop } => PacketSlots::Forwarded {
                origin: f(origin),
                hop: f(hop),
            },
        }
    }

    /// Fallible functor action: transform each slot in order (`origin`, then `hop` when `Forwarded`).
    pub(crate) fn try_map<U, E>(
        self,
        mut f: impl FnMut(T) -> std::result::Result<U, E>,
    ) -> std::result::Result<PacketSlots<U>, E> {
        match self {
            Self::OriginOnly(origin) => Ok(PacketSlots::OriginOnly(f(origin)?)),
            Self::Forwarded { origin, hop } => Ok(PacketSlots::Forwarded {
                origin: f(origin)?,
                hop: f(hop)?,
            }),
        }
    }

    /// The origin's slot.
    #[cfg(test)]
    pub(crate) const fn origin(&self) -> &T {
        match self {
            Self::OriginOnly(origin) | Self::Forwarded { origin, .. } => origin,
        }
    }

    /// The current hop's slot (`origin` when `OriginOnly`, `hop` when `Forwarded`).
    #[cfg(test)]
    pub(crate) const fn hop(&self) -> &T {
        match self {
            Self::OriginOnly(origin) => origin,
            Self::Forwarded { hop, .. } => hop,
        }
    }

    /// Iterate over the 1 or 2 slots in order (`origin`, then `hop` when `Forwarded`).
    pub(crate) fn into_iter_slots(self) -> impl Iterator<Item = T> {
        let (first, second) = match self {
            Self::OriginOnly(origin) => (Some(origin), None),
            Self::Forwarded { origin, hop } => (Some(origin), Some(hop)),
        };
        [first, second].into_iter().flatten()
    }
}
