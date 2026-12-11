//! The mail descriptor `μ(d)`: a recipient's opt-in to mail, and the key mail is sealed to.
//!
//! ```text
//!   μ(d) = (d, pk, ek, network, freshness, lease end, sig)      heard at the dot of its element
//!   sig  = the delegatee's signature, carrying the delegation that authorizes it
//!   ek   = body.kem_public_key, checked against sig.delegation.delegatee_kem_digest()
//! ```
//!
//! The service descriptor of the DNS relay carries the account key, which a wallet account
//! (EIP-191, BIP-137) cannot decrypt with; mail is sealed to the delegatee's post-quantum hybrid
//! `Secp256k1MlKem768` key instead (#928, #1410).
//!
//! Law (key): `ek` is admitted iff `sig` verifies under `d` AND `ek.commitment_digest()` equals
//! `sig.delegation.delegatee_kem_digest()`, binding `ek` cryptographically to the exact hybrid KEM
//! public key authorized by the delegator for the signing session.
//!
//! A recipient publishes `μ(d)` on its own [`descriptor_topic`], under the registry lease (#918,
//! the lease law of `descriptor`), so a gateway finds it with one fetch, and the newest live
//! descriptor wins (`latest_valid_by_did`).

use std::borrow::Borrow;

use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::domain_tag;
use rings_core::ecc::VerificationPublicKey;
use rings_core::error::Error;
use rings_core::error::Result;
use rings_core::message::DomainTag;
use rings_core::message::MessageSigner;
use rings_core::message::MessageVerification;
use rings_core::message::SigningDomain;
use serde::Deserialize;
use serde::Serialize;

use crate::descriptor::latest_valid_by_did;
use crate::descriptor::sign_descriptor_body;
use crate::descriptor::RegistryElement;
use crate::descriptor::SignedDescriptor;
use crate::descriptor::SignedDescriptorBody;

/// Message family of the mail descriptor signature.
const MAIL_DESCRIPTOR_DOMAIN_TAG: DomainTag = domain_tag!("rings-node:mail-descriptor");

/// The data topic `did` publishes its mail descriptor on: `"mail_descriptor:" ‖ d`.
///
/// Law: injective in `did`, and disjoint from [`mail_topic`](super::mail_topic) and from every
/// registry and DNS relay topic, none of which starts with `mail_descriptor:`.
pub fn descriptor_topic(did: Did) -> String {
    format!("mail_descriptor:{did}")
}

/// Where a gateway writes a recipient's mail, and the key it seals it to: what a live
/// [`MailDescriptor`] and its signature say.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MailRecipient {
    /// The recipient's DID, whose [`mail_topic`](super::mail_topic) the mail is written to.
    pub did: Did,
    /// The hybrid `Secp256k1MlKem768PublicKey` (`1,217` bytes) the mail is sealed to.
    pub encryption_key: Secp256k1MlKem768PublicKey,
}

/// Descriptor fields covered by the mail-descriptor signature.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct MailDescriptorBody {
    /// DID of the recipient's account.
    pub did: Did,
    /// Account public key corresponding to `did`.
    pub public_key: VerificationPublicKey,
    /// Session hybrid KEM encapsulation key (`1,217` bytes), bound to the signing session's
    /// [`rings_core::delegation::Delegation::delegatee_kem_digest`].
    pub kem_public_key: Secp256k1MlKem768PublicKey,
    /// Network identifier.
    pub network_id: u32,
    /// Freshness window `T` in milliseconds (see the lease law of `descriptor`).
    pub fresh_for_ms: u64,
    /// Lease end `ℓ` in milliseconds since Unix epoch.
    pub expires_at_ms: u64,
}

impl MailDescriptorBody {
    /// The bytes the signature covers.
    fn signing_data(&self) -> Result<Vec<u8>> {
        rings_codec::serialize(self).map_err(Error::CodecSerialize)
    }
}

impl SignedDescriptorBody for MailDescriptorBody {
    type Descriptor = MailDescriptor;

    const DOMAIN_TAG: DomainTag = MAIL_DESCRIPTOR_DOMAIN_TAG;

    fn body_did(&self) -> Did {
        self.did
    }

    fn body_public_key(&self) -> &VerificationPublicKey {
        &self.public_key
    }

    fn body_network_id(&self) -> u32 {
        self.network_id
    }

    fn body_signing_data(&self) -> Result<Vec<u8>> {
        self.signing_data()
    }

    fn into_signed_descriptor(self, signature: MessageVerification) -> Self::Descriptor {
        MailDescriptor {
            body: self,
            signature,
            heartbeat_at_ms: 0,
        }
    }
}

/// Signed descriptor of a recipient that takes mail.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct MailDescriptor {
    /// The signed fields.
    pub body: MailDescriptorBody,
    /// Signature covering `body`, by the delegatee whose key mail is sealed to.
    pub signature: MessageVerification,
    /// When the reader last heard this descriptor, in milliseconds since Unix epoch: the dot of
    /// its element. Not signed and not encoded (see the lease law of `descriptor`); `0` until
    /// heard.
    #[serde(skip)]
    pub heartbeat_at_ms: u128,
}

impl MailDescriptor {
    /// Create and sign a descriptor after checking that `body.kem_public_key` matches the signing
    /// delegation's `delegatee_kem_digest`.
    pub fn new_signed(
        body: MailDescriptorBody,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
    ) -> Result<Self> {
        if body.kem_public_key.commitment_digest() != signer.delegation().delegatee_kem_digest() {
            return Err(Error::DelegateeKemDigestMismatch);
        }
        sign_descriptor_body(
            body,
            signer,
            "mail descriptor DID/public key/session mismatch",
        )
    }

    /// The hybrid KEM key mail to this descriptor's recipient is sealed to, `ek`: admitted iff the
    /// signature verifies under `network_id` at `now_ms` AND `body.kem_public_key`'s commitment
    /// digest matches the signing delegation's `delegatee_kem_digest` (the key law).
    pub fn encryption_key_at(
        &self,
        network_id: u32,
        now_ms: u128,
    ) -> Option<Secp256k1MlKem768PublicKey> {
        let domain = SigningDomain::new(MAIL_DESCRIPTOR_DOMAIN_TAG, network_id);
        let data = self.body.signing_data().ok()?;
        if !self.signature.verify_at(domain, &data, now_ms) {
            return None;
        }
        if !self.descriptor_verify_body_binding() {
            return None;
        }
        Some(self.body.kem_public_key.clone())
    }

    /// Where mail to `did` goes and the key it is sealed to: the newest descriptor among
    /// `descriptors` that is signed for `did`, verifies under the overlay `network_id` and is
    /// live at `now_ms`, with its key.
    pub fn live_recipient(
        descriptors: impl IntoIterator<Item = Self>,
        did: Did,
        now_ms: u128,
        network_id: u32,
    ) -> Option<MailRecipient> {
        let descriptor = latest_valid_by_did(
            descriptors
                .into_iter()
                .filter(|descriptor| descriptor.body.did == did),
            now_ms,
            network_id,
            false,
        )
        .into_iter()
        .next()?;
        // `latest_valid_by_did` already verified signature, delegation, liveness, network_id, and
        // `descriptor_verify_body_binding` (KEM commitment) at `(network_id, now_ms)`.
        Some(MailRecipient {
            did,
            encryption_key: descriptor.body.kem_public_key,
        })
    }
}

impl SignedDescriptor for MailDescriptor {
    type Body = MailDescriptorBody;

    fn descriptor_did(&self) -> Did {
        self.body.did
    }

    fn descriptor_public_key(&self) -> &VerificationPublicKey {
        &self.body.public_key
    }

    fn descriptor_network_id(&self) -> u32 {
        self.body.network_id
    }

    fn descriptor_signature(&self) -> &MessageVerification {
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

    fn descriptor_signing_data(&self) -> Result<Vec<u8>> {
        self.body.signing_data()
    }

    fn heard_at(self, heartbeat_at_ms: u128) -> Self {
        Self {
            heartbeat_at_ms,
            ..self
        }
    }

    fn descriptor_verify_body_binding(&self) -> bool {
        self.body.kem_public_key.commitment_digest()
            == self.signature.delegation.delegatee_kem_digest()
    }
}

impl RegistryElement for MailDescriptor {}
