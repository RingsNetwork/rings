//! Shared helpers for signed DHT descriptors.
//!
//! A descriptor is signed by the node's [`MessageSigner`], so its signature is bound to the
//! signer's overlay exactly like every other message, and verified under the *receiver's*
//! overlay. The body also carries `network_id` as a signed field; signing refuses a body whose
//! stated overlay differs from the signer's, so a verified descriptor's stated overlay is the
//! overlay it was signed for, and a descriptor issued in one overlay does not verify in another.
//!
//! Lease law (#918; removal-stability paper, Laws 8 and 9): a descriptor is a signed lease. Its
//! body signs the lease end `expires_at_ms = ℓ` and the freshness window `fresh_for_ms = T`,
//! and nothing that changes between heartbeats, so its bytes are fixed for the lease and a
//! heartbeat re-appends them, which raises their dot without writing a remove. The time a
//! reader last heard the descriptor, `heartbeat_at_ms = τ*`, is the dot of its element in the
//! fetched carrier: it is not signed and not encoded, so a re-append or a forged dot can raise
//! it, but never past the signed `ℓ`. A reader at `t` holds the descriptor live iff it verifies,
//! its terms are admissible, `ℓ ≤ t + Λ + σ` (`registry_lease`, equal to the CRDT element horizon
//! `H = MAX_TTL_MS`) and `T ≤ L` (`registry_carrier_retention`, equal to `DEFAULT_TTL_MS`), and
//! `t ≤ ℓ` and `t ≤ τ* + T + σ`. The terms are the signer's choice, so the reader bounds them: a
//! lease longer than `Λ`, or a window longer than carrier retention `L`, is never live, and a
//! registrant that stops is listed at most `Λ + σ` after its last write against any signer,
//! writer or syncer.

use std::borrow::Borrow;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use rings_core::consts::DEFAULT_TTL_MS;
use rings_core::consts::MAX_TTL_MS;
use rings_core::consts::TS_OFFSET_TOLERANCE_MS;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::entry::Entry as DhtEntry;
use rings_core::dht::Did;
use rings_core::ecc::VerificationPublicKey;
use rings_core::error::Error;
use rings_core::error::Result;
use rings_core::message::DomainTag;
use rings_core::message::MessageSigner;
use rings_core::message::MessageVerification;
use rings_core::message::SigningDomain;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// The signed fields of one descriptor kind.
pub trait SignedDescriptorBody: Sized {
    /// Concrete signed descriptor type produced from `Self`.
    type Descriptor;

    /// Message family of this descriptor kind.
    const DOMAIN_TAG: DomainTag;

    /// Return the signer's account DID stated in the body.
    fn body_did(&self) -> Did;
    /// Return the signer's account verification public key stated in the body.
    fn body_public_key(&self) -> &VerificationPublicKey;
    /// Return the overlay network identifier stated in the body.
    fn body_network_id(&self) -> u32;
    /// Canonical byte serialization covered by the descriptor signature.
    fn body_signing_data(&self) -> Result<Vec<u8>>;
    /// Assemble the signed descriptor from `self` and `signature`.
    fn into_signed_descriptor(self, signature: MessageVerification) -> Self::Descriptor;
}

/// The registry lease `Λ`: the CRDT data element horizon `H` (`MAX_TTL_MS`, 100 min), so a
/// registrant renews only once per horizon and leaves at most 1-2 descriptors instead of 11-13
/// expired copies (#1464).
pub const fn registry_lease() -> Duration {
    Duration::from_millis(MAX_TTL_MS)
}

/// Carrier retention bound `L` (`DEFAULT_TTL_MS`, 10 min) stamped by `storage_append_data`:
/// bounds every signed freshness window `fresh_for_ms` and the registration refresh bound so a
/// carrier never expires before a live descriptor's freshness window (#1464).
pub const fn registry_carrier_retention() -> Duration {
    Duration::from_millis(DEFAULT_TTL_MS)
}

/// Alias for [`registry_lease`] retained for compatibility with Stage 1 callers (#1464).
pub const fn registry_lease_max() -> Duration {
    registry_lease()
}

/// Sign `body` with the node's authority.
///
/// Pre: the body names the signer's account and public key, and states the signer's overlay.
pub fn sign_descriptor_body<B>(
    body: B,
    signer: MessageSigner<impl Borrow<DelegateeKey>>,
    mismatch_message: &'static str,
) -> Result<B::Descriptor>
where
    B: SignedDescriptorBody,
{
    let did = body.body_did();
    if body.body_public_key().did() != did || signer.delegator_did() != did {
        return Err(Error::InvalidMessage(mismatch_message.to_string()));
    }
    if body.body_network_id() != signer.network_id() {
        return Err(Error::InvalidMessage(
            "descriptor states an overlay other than the signer's".to_string(),
        ));
    }

    let signature = signer.sign(B::DOMAIN_TAG, &body.body_signing_data()?)?;
    Ok(body.into_signed_descriptor(signature))
}

/// A published descriptor: its body plus the signature over it.
pub trait SignedDescriptor: Sized {
    /// The body this descriptor was signed from; fixes the message family.
    type Body: SignedDescriptorBody<Descriptor = Self>;

    /// Return the signer's account DID stated in the descriptor.
    fn descriptor_did(&self) -> Did;
    /// Return the signer's account verification public key stated in the descriptor.
    fn descriptor_public_key(&self) -> &VerificationPublicKey;
    /// The overlay the body states.
    fn descriptor_network_id(&self) -> u32;
    /// Return the signature envelope attached to this descriptor.
    fn descriptor_signature(&self) -> &MessageVerification;
    /// When a reader last heard this descriptor, `τ*`: unsigned (see the lease law).
    fn descriptor_heartbeat_at_ms(&self) -> u128;
    /// The signed lease end `ℓ`.
    fn descriptor_expires_at_ms(&self) -> u64;
    /// The signed freshness window `T`.
    fn descriptor_fresh_for_ms(&self) -> u64;
    /// Canonical byte serialization covered by the descriptor signature.
    fn descriptor_signing_data(&self) -> Result<Vec<u8>>;
    /// This descriptor as heard at `heartbeat_at_ms`, its element's dot: the one unsigned field.
    fn heard_at(self, heartbeat_at_ms: u128) -> Self;

    /// Optional descriptor-specific body binding check evaluated after signature verification
    /// (for example `MailDescriptor` checking that its advertised `kem_public_key` matches the
    /// signing delegation's `delegatee_kem_digest`).
    fn descriptor_verify_body_binding(&self) -> bool {
        true
    }

    /// Verify the signature under the receiver's overlay `network_id`, the DID/public-key
    /// binding of the signer, and that the body states that same overlay, so a verified
    /// descriptor's stated overlay is the overlay it was signed for.
    fn descriptor_verify_signature(&self, network_id: u32) -> bool {
        self.descriptor_verify_signature_at(network_id, rings_core::utils::get_epoch_ms())
    }

    /// Verify the descriptor's signature, stated overlay, and delegation liveness at `at_ms`.
    fn descriptor_verify_signature_at(&self, network_id: u32, at_ms: u128) -> bool {
        if self.descriptor_network_id() != network_id {
            return false;
        }
        let did = self.descriptor_did();
        let public_key = self.descriptor_public_key();
        let signature = self.descriptor_signature();
        if public_key.did() != did || signature.delegation.delegator_did() != did {
            return false;
        }

        let Ok(delegatee_public_key) = signature.delegation.delegator_verification_pubkey() else {
            return false;
        };
        if &delegatee_public_key != public_key {
            return false;
        }

        let Ok(data) = self.descriptor_signing_data() else {
            return false;
        };
        let domain =
            SigningDomain::new(<Self::Body as SignedDescriptorBody>::DOMAIN_TAG, network_id);
        signature.verify_at(domain, &data, at_ms) && self.descriptor_verify_body_binding()
    }

    /// The last instant a reader holds this descriptor live: `min(ℓ, τ* + T + σ)`.
    fn descriptor_live_until_ms(&self) -> u128 {
        let heard_until = self
            .descriptor_heartbeat_at_ms()
            .saturating_add(u128::from(self.descriptor_fresh_for_ms()))
            .saturating_add(TS_OFFSET_TOLERANCE_MS);
        u128::from(self.descriptor_expires_at_ms()).min(heard_until)
    }

    /// Whether this descriptor is no longer live at `now_ms`: its lease ended, or it was not
    /// heard within its freshness window and the skew tolerance.
    fn descriptor_is_expired_at(&self, now_ms: u128) -> bool {
        self.descriptor_live_until_ms() < now_ms
    }

    /// Whether the signed lease terms are within the reader's bounds at `now_ms`: the lease
    /// ends at most `Λ + σ` (`registry_lease`) from now and the freshness window stays within
    /// carrier retention `L` (`registry_carrier_retention`). A longer lease or window is the
    /// signer's choice, not a registry's, so it is never live.
    fn descriptor_terms_admissible_at(&self, now_ms: u128) -> bool {
        let lease_ms = registry_lease().as_millis();
        let carrier_retention_ms = registry_carrier_retention().as_millis();
        u128::from(self.descriptor_expires_at_ms())
            <= now_ms
                .saturating_add(lease_ms)
                .saturating_add(TS_OFFSET_TOLERANCE_MS)
            && u128::from(self.descriptor_fresh_for_ms()) <= carrier_retention_ms
    }

    /// Whether a reader at `now_ms` in overlay `network_id` lists this descriptor: it verifies,
    /// its terms are admissible, and it is not expired (the lease law).
    fn descriptor_is_live_at(&self, now_ms: u128, network_id: u32) -> bool {
        self.descriptor_verify_signature_at(network_id, now_ms)
            && self.descriptor_terms_admissible_at(now_ms)
            && !self.descriptor_is_expired_at(now_ms)
    }

    /// Return whether this descriptor supersedes `other` of the same key: the later lease wins,
    /// then the later heartbeat, and a tie is decided by `(signed body, signature)`, so the order
    /// is total on distinct descriptors. The lease leads because it is signed: a replayed older
    /// lease can be heard later than the current one, but never outranks it. A descriptor whose
    /// content fails to encode never supersedes, and is superseded by one that encodes.
    fn supersedes(&self, other: &Self) -> bool {
        let rank = |descriptor: &Self| {
            (
                descriptor.descriptor_expires_at_ms(),
                descriptor.descriptor_heartbeat_at_ms(),
            )
        };
        let content = |descriptor: &Self| {
            Some((
                descriptor.descriptor_signing_data().ok()?,
                rings_codec::serialize(descriptor.descriptor_signature()).ok()?,
            ))
        };
        rank(self)
            .cmp(&rank(other))
            .then_with(|| content(self).cmp(&content(other)))
            == std::cmp::Ordering::Greater
    }
}

/// Select the newest descriptor per DID that verifies under the receiver's overlay.
pub fn latest_valid_by_did<D>(
    descriptors: impl IntoIterator<Item = D>,
    now_ms: u128,
    network_id: u32,
    include_expired: bool,
) -> Vec<D>
where
    D: SignedDescriptor,
{
    latest_valid_by_key(
        descriptors,
        SignedDescriptor::descriptor_did,
        now_ms,
        network_id,
        include_expired,
    )
    .into_values()
    .collect()
}

/// Select the newest descriptor per `key` that verifies under the receiver's overlay, and live at
/// `now_ms` unless `include_expired`: the join `⊔` of the descriptors under
/// [`SignedDescriptor::supersedes`] within each key, a total order, so the selection does not
/// depend on the input order.
pub fn latest_valid_by_key<K, D>(
    descriptors: impl IntoIterator<Item = D>,
    key: impl Fn(&D) -> K,
    now_ms: u128,
    network_id: u32,
    include_expired: bool,
) -> BTreeMap<K, D>
where
    K: Ord,
    D: SignedDescriptor,
{
    let mut latest = BTreeMap::<K, D>::new();
    for descriptor in descriptors {
        if include_expired {
            if !descriptor.descriptor_verify_signature_at(network_id, now_ms) {
                continue;
            }
        } else if !descriptor.descriptor_is_live_at(now_ms, network_id) {
            continue;
        }
        match latest.entry(key(&descriptor)) {
            Entry::Occupied(mut entry) => {
                if descriptor.supersedes(entry.get()) {
                    entry.insert(descriptor);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(descriptor);
            }
        }
    }
    latest
}

/// A descriptor as one element of its DHT registry: the element is the descriptor's codec
/// encoding, carried as is.
///
/// Law (round trip): `from_element(to_element(d)) = Ok(d)`.
pub trait RegistryElement: Serialize + DeserializeOwned {
    /// This descriptor as a registry element.
    fn to_element(&self) -> Result<Bytes> {
        rings_codec::serialize(self)
            .map(Bytes::from)
            .map_err(Error::CodecSerialize)
    }

    /// The descriptor the registry element `element` encodes.
    fn from_element(element: &[u8]) -> Result<Self> {
        rings_codec::deserialize(element).map_err(Error::CodecDeserialize)
    }
}

/// The registry elements of `entry`, each with the issue time of its dot, `τ*`: the time the
/// newest write of those bytes was stamped, which a heartbeat's re-append raises.
///
/// Law: a served carrier is normalized, so its dots align with its elements; an element without
/// a dot (none in a normalized carrier) is not heard and is skipped.
pub fn heard_elements(entry: &DhtEntry) -> impl Iterator<Item = (&Bytes, u128)> {
    entry.data.iter().zip(
        entry
            .crdt
            .dots
            .iter()
            .map(|dot| dot.version.logical_time_ms),
    )
}

/// Decode every element of `entry` as `D`, heard at its dot; elements that do not decode are
/// skipped.
pub fn heard_descriptors<D>(entry: &DhtEntry) -> Vec<D>
where D: SignedDescriptor + RegistryElement {
    heard_elements(entry)
        .filter_map(|(element, heard_at_ms)| {
            D::from_element(element)
                .ok()
                .map(|descriptor| descriptor.heard_at(heard_at_ms))
        })
        .collect()
}

/// Generate standard [`SignedDescriptor`] accessor and `heard_at` implementations for node
/// descriptor types with either flat fields or a nested `body` field.
macro_rules! impl_signed_descriptor {
    (flat $ty:ty, body = $body:ty $(, { $($extra:tt)* })?) => {
        impl crate::descriptor::SignedDescriptor for $ty {
            type Body = $body;

            fn descriptor_did(&self) -> rings_core::dht::Did {
                self.did
            }

            fn descriptor_public_key(&self) -> &rings_core::ecc::VerificationPublicKey {
                &self.public_key
            }

            fn descriptor_network_id(&self) -> u32 {
                self.network_id
            }

            fn descriptor_signature(&self) -> &rings_core::message::MessageVerification {
                &self.signature
            }

            fn descriptor_heartbeat_at_ms(&self) -> u128 {
                self.heartbeat_at_ms
            }

            fn descriptor_expires_at_ms(&self) -> u64 {
                self.expires_at_ms
            }

            fn descriptor_fresh_for_ms(&self) -> u64 {
                self.fresh_for_ms
            }

            fn descriptor_signing_data(&self) -> rings_core::error::Result<Vec<u8>> {
                self.signing_data()
            }

            fn heard_at(self, heartbeat_at_ms: u128) -> Self {
                Self {
                    heartbeat_at_ms,
                    ..self
                }
            }

            $($($extra)*)?
        }
    };
    (nested $ty:ty, body = $body:ty $(, { $($extra:tt)* })?) => {
        impl crate::descriptor::SignedDescriptor for $ty {
            type Body = $body;

            fn descriptor_did(&self) -> rings_core::dht::Did {
                self.body.did
            }

            fn descriptor_public_key(&self) -> &rings_core::ecc::VerificationPublicKey {
                &self.body.public_key
            }

            fn descriptor_network_id(&self) -> u32 {
                self.body.network_id
            }

            fn descriptor_signature(&self) -> &rings_core::message::MessageVerification {
                &self.signature
            }

            fn descriptor_heartbeat_at_ms(&self) -> u128 {
                self.heartbeat_at_ms
            }

            fn descriptor_expires_at_ms(&self) -> u64 {
                self.body.expires_at_ms
            }

            fn descriptor_fresh_for_ms(&self) -> u64 {
                self.body.fresh_for_ms
            }

            fn descriptor_signing_data(&self) -> rings_core::error::Result<Vec<u8>> {
                self.body.signing_data()
            }

            fn heard_at(self, heartbeat_at_ms: u128) -> Self {
                Self {
                    heartbeat_at_ms,
                    ..self
                }
            }

            $($($extra)*)?
        }
    };
}
pub(crate) use impl_signed_descriptor;
