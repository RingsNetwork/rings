#![deny(missing_docs)]
#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;
#[cfg(test)]
use std::sync::LazyLock;
#[cfg(test)]
use std::sync::Mutex;

use async_trait::async_trait;
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde::Serialize;

use super::encoder::Decoder;
use super::encoder::Encoded;
use super::encoder::Encoder;
use super::protocols::DomainTag;
use super::protocols::HopBudget;
use super::protocols::MessageRelay;
use super::protocols::MessageSigner;
use super::protocols::MessageVerification;
use super::protocols::MessageVerificationExt;
use super::protocols::SigningDomain;
use super::replay::StreamKey;
use super::replay::TransactionDigest;
use crate::delegation::DelegateeKey;
use crate::delegation::Delegation;
use crate::delegation::DelegatorAuthorization;
use crate::delegation::EstablishedDelegation;
use crate::dht::delivery::NextHop;
use crate::dht::delivery::RouteStage;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::domain_tag;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;
use crate::message::verify_message_under;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::message::MessageKind;
use crate::swarm::link_crypto::LinkSessionKeys;
#[cfg(test)]
use crate::utils::get_epoch_ms;

mod forwarder;
mod frame;
mod wire;

pub use self::forwarder::ForwarderProof;
pub use self::forwarder::LinkMacProof;
pub(crate) use self::frame::may_start_compressed_payload;
pub use self::frame::PeerWireVersion;
pub use self::frame::WireVersionMismatch;
pub use self::frame::WIRE_VERSION;
pub(crate) use self::wire::DelegationRef;
pub(crate) use self::wire::LinkControl;
pub(crate) use self::wire::LinkFrame;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) use self::wire::PacketRoute;
pub(crate) use self::wire::PacketSlots;
pub(crate) use self::wire::SlotEncoding;
pub(crate) use self::wire::WirePayload;
pub(crate) use self::wire::MAX_COMPRESSED_FRAME_WIRE_BYTES;
#[cfg(test)]
pub(crate) use self::wire::MAX_COMPRESSED_PAYLOAD_BYTES;
#[cfg(test)]
pub(crate) use self::wire::WIRE_COMPRESSION_DICT;

/// Message family of the [`Transaction`] signature: the origin's authorship of a message.
const TRANSACTION_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-core:message-verification:transaction");
/// Message family of the [`MessagePayload`] signature: one hop's authorship of a forwarded
/// envelope. Distinct from [`TRANSACTION_DOMAIN_TAG`] so the two signatures over the same
/// transaction hash are never interchangeable.
const PAYLOAD_DOMAIN_TAG: DomainTag = domain_tag!("rings-core:message-verification:payload");
#[cfg(test)]
static TEST_TRANSACTION_SEQUENCES: LazyLock<Mutex<std::collections::BTreeMap<StreamKey, u64>>> =
    LazyLock::new(|| Mutex::new(std::collections::BTreeMap::new()));

#[cfg(test)]
fn next_test_transaction_sequence(key: StreamKey) -> Result<u64> {
    let mut sequences = TEST_TRANSACTION_SEQUENCES
        .lock()
        .map_err(|_| Error::TransactionReplayStateInvalid)?;
    let Some(last) = sequences.get_mut(&key) else {
        sequences.insert(key, 0);
        return Ok(0);
    };
    let next = last
        .checked_add(1)
        .ok_or(Error::TransactionSequenceExhausted { key })?;
    *last = next;
    Ok(next)
}

/// The digest both signatures of a payload cover: every signed field of the transaction,
/// bound to the origin delegator DID so swapping the delegation slot for another delegator
/// sharing the same delegatee key invalidates the transaction signature.
///
/// `origin` and `destination` are fixed-width 20-byte DIDs, and `reply_via` is encoded as a
/// presence byte followed by the DID when present, before the variable-length `data`, so the
/// encoding stays injective.
fn hash_transaction(
    origin: Did,
    destination: Did,
    tx_id: uuid::Uuid,
    sequence: u64,
    reply_via: Option<Did>,
    data: &[u8],
) -> [u8; 32] {
    let mut msg = vec![];

    msg.extend_from_slice(origin.as_bytes());
    msg.extend_from_slice(destination.as_bytes());
    msg.extend_from_slice(tx_id.as_bytes());
    msg.extend_from_slice(&sequence.to_be_bytes());
    match reply_via {
        Some(peer) => {
            msg.push(1);
            msg.extend_from_slice(peer.as_bytes());
        }
        None => msg.push(0),
    }
    msg.extend_from_slice(data);

    keccak256(&msg)
}

/// All messages transmitted in RingsNetwork should be wrapped by `Transaction`.
/// It additionally offer destination, tx_id and verification.
///
/// Every reply to a transaction is addressed to the transaction's [origin](Self::origin), and
/// takes one of two routes. Only the successor answer a node needs while it has no
/// predecessor (`FindSuccessorReport`) first goes through [`reply_via`](Self::reply_via) when
/// the origin signed one; a connect-signaling reply retraces, hop by linked hop, the path its
/// request recorded (#947); every other report routes straight toward the origin. No other
/// return address exists, so a request can direct no reply at a third party except the one
/// bounded successor answer at the one peer the origin itself named, which receives it whole
/// and hands it on only over a direct link to the origin (see [`crate::dht::delivery`]).
///
/// To transmit `Transaction` in RingsNetwork, user should build
/// [MessagePayload] and use [PayloadSender] to send.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct Transaction {
    /// The destination of this message.
    pub destination: Did,
    /// The transaction ID.
    /// Remote peer should use same tx_id when response.
    pub tx_id: uuid::Uuid,
    /// Monotonic sequence inside the origin account's destination-scoped stream.
    pub sequence: u64,
    /// The peer the origin's successor answers (`FindSuccessorReport`) return through while no
    /// node is known to route to the origin: its nearest linked successor whenever it has no
    /// predecessor, i.e. while it joins and again after its predecessor departs until a new one
    /// notifies it; `None` otherwise. Signed with the rest of the transaction, so only the
    /// origin chooses it.
    pub reply_via: Option<Did>,
    /// Serialized message body (`rings_codec::serialize` bytes, $O(1)$ refcount-cloned across
    /// relay hops).
    pub data: Bytes,
    /// This field holds a signature from a node,
    /// which is used to prove that the transaction was created by that node.
    pub verification: MessageVerification,
}

impl fmt::Debug for Transaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("destination", &self.destination)
            .field("tx_id", &self.tx_id)
            .field("sequence", &self.sequence)
            .field("reply_via", &self.reply_via)
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

/// `MessagePayload` is used to transmit data between nodes.
/// The data should be packed by [Transaction].
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct MessagePayload {
    /// Payload data
    pub transaction: Transaction,
    /// The relay carrier: the next hop, the destination, and the forwards left.
    pub relay: MessageRelay,
    /// Optional forwarding-hop proof (`None` when emitted by the transaction origin;
    /// `Some` when forwarded by a distinct intermediate relay, #1369 / #1402).
    pub forwarder: Option<ForwarderProof>,
}

impl fmt::Debug for MessagePayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessagePayload")
            .field("transaction", &self.transaction)
            .field("relay", &self.relay)
            .finish()
    }
}

impl Transaction {
    /// Wrap data: serialize it with [rings_codec::serialize], then sign it, `reply_via`
    /// included, with `signer` at the current epoch timestamp. `reply_via` names the peer the
    /// origin's successor answers return through; a reply, or any transaction whose origin has
    /// a predecessor, names `None`.
    pub fn new<T>(
        destination: Did,
        tx_id: uuid::Uuid,
        sequence: u64,
        reply_via: Option<Did>,
        data: T,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
    ) -> Result<Self>
    where
        T: Serialize,
    {
        Self::new_at(
            destination,
            tx_id,
            sequence,
            reply_via,
            data,
            signer,
            crate::utils::get_epoch_ms(),
        )
    }

    /// Wrap data and sign it with `signer` stamped at the explicit epoch timestamp `ts_ms`.
    pub fn new_at<T>(
        destination: Did,
        tx_id: uuid::Uuid,
        sequence: u64,
        reply_via: Option<Did>,
        data: T,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        ts_ms: u128,
    ) -> Result<Self>
    where
        T: Serialize,
    {
        let bytes = Bytes::from(rings_codec::serialize(&data).map_err(Error::CodecSerialize)?);
        Self::from_serialized_at(
            destination,
            tx_id,
            sequence,
            reply_via,
            bytes,
            signer,
            ts_ms,
        )
    }

    /// Sign pre-serialized `data` bytes with `signer` stamped at `ts_ms`.
    fn from_serialized_at(
        destination: Did,
        tx_id: uuid::Uuid,
        sequence: u64,
        reply_via: Option<Did>,
        data: Bytes,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        ts_ms: u128,
    ) -> Result<Self> {
        let msg_hash = hash_transaction(
            signer.delegator_did(),
            destination,
            tx_id,
            sequence,
            reply_via,
            &data,
        );
        let verification = signer.sign_at(TRANSACTION_DOMAIN_TAG, &msg_hash, ts_ms)?;
        Ok(Self {
            destination,
            tx_id,
            sequence,
            reply_via,
            data,
            verification,
        })
    }

    /// The digest both the origin's and each hop's signature cover.
    pub(crate) fn signed_hash(&self) -> [u8; 32] {
        hash_transaction(
            self.origin(),
            self.destination,
            self.tx_id,
            self.sequence,
            self.reply_via,
            &self.data,
        )
    }

    /// The origin of this transaction: the account that authorized the session it is signed
    /// by, i.e. [`MessageVerificationExt::signer`] under the name the routing layer uses for it.
    /// This is the ring position a request is authorized against and the address its report is
    /// routed to; it is never the session id, which names a key, not a node.
    pub fn origin(&self) -> Did {
        self.signer()
    }

    /// Traffic class implied by this transaction's signed data: the class of the message
    /// kind it carries. Sender and receiver both derive a stream's class this way, so the
    /// class needs no field of its own on the wire.
    pub fn class(&self) -> Result<MessageCategory> {
        MessageKind::from_wire(&self.data).map(MessageKind::class)
    }

    /// Destination-scoped stream identity under the receiver's overlay: one sequence stream
    /// per `(origin, destination, class)`.
    pub fn stream_key(&self, network_id: u32) -> Result<StreamKey> {
        Ok(StreamKey::new(
            network_id,
            self.origin(),
            self.destination,
            self.class()?,
        ))
    }

    /// Digest of this exact signed transaction, including its delegation and signature.
    pub fn digest(&self) -> Result<TransactionDigest> {
        let wire = rings_codec::serialize(self).map_err(Error::CodecSerialize)?;
        Ok(TransactionDigest::new(keccak256(&wire)))
    }

    /// Deserializes the data field into a `T` instance.
    pub fn data<T>(&self) -> Result<T>
    where T: DeserializeOwned {
        rings_codec::deserialize(&self.data).map_err(Error::CodecDeserialize)
    }
}

impl MessagePayload {
    /// Create new `MessagePayload`.
    /// Need [Transaction], [MessageSigner] and [MessageRelay].
    ///
    /// When `signer`'s delegation equals the origin `transaction.verification.delegation` (every
    /// locally originated 1-hop or Hop 0 send), no second signature is computed (`forwarder` is
    /// `None`); only intermediate forwarding hops (`signer != origin`) sign `PAYLOAD_DOMAIN_TAG`.
    pub fn new(
        transaction: Transaction,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        relay: MessageRelay,
    ) -> Result<Self> {
        let forwarder = if signer.delegation() == transaction.verification.delegation {
            None
        } else {
            let signed_hash = transaction.signed_hash();
            Some(ForwarderProof::Signature(
                signer.sign(PAYLOAD_DOMAIN_TAG, &signed_hash)?,
            ))
        };
        Ok(Self {
            transaction,
            relay,
            forwarder,
        })
    }

    /// A locally originated payload: a fresh carrier with the full hop budget leaving along
    /// the delivery decision `hop`, over a transaction that names `reply_via`.
    pub fn new_send_with_sequence<T>(
        data: T,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        hop: NextHop,
        destination: Did,
        sequence: u64,
        reply_via: Option<Did>,
    ) -> Result<Self>
    where
        T: Serialize,
    {
        let tx_id = crate::utils::new_uuid();
        let transaction = Transaction::new(
            destination,
            tx_id,
            sequence,
            reply_via,
            data,
            signer.by_ref(),
        )?;
        let relay = MessageRelay::new(hop, transaction.destination, HopBudget::MAX);
        Ok(Self {
            transaction,
            relay,
            forwarder: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_send<T>(
        data: T,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
        next_hop: Did,
        destination: Did,
    ) -> Result<Self>
    where
        T: Serialize,
    {
        // Tests also sign data that is not a `Message`; it implies no class, and its sequence
        // comes from the Application stream.
        let bytes = Bytes::from(rings_codec::serialize(&data).map_err(Error::CodecSerialize)?);
        let class =
            MessageKind::from_wire(&bytes).map_or(MessageCategory::Application, MessageKind::class);
        let sequence = next_test_transaction_sequence(StreamKey::new(
            signer.network_id(),
            signer.delegator_did(),
            destination,
            class,
        ))?;
        let tx_id = crate::utils::new_uuid();
        let transaction = Transaction::from_serialized_at(
            destination,
            tx_id,
            sequence,
            None,
            bytes,
            signer.by_ref(),
            crate::utils::get_epoch_ms(),
        )?;
        let relay = MessageRelay::new(
            NextHop::toward(next_hop),
            transaction.destination,
            HopBudget::MAX,
        );
        Ok(Self {
            transaction,
            relay,
            forwarder: None,
        })
    }

    /// The active delegation slot(s) of this payload: `OriginOnly` when `forwarder` carries no
    /// public delegation (`None` or [`ForwarderProof::LinkMac`]), or `Forwarded { origin, hop }`
    /// when re-signed with [`ForwarderProof::Signature`].
    pub(crate) const fn delegations(&self) -> PacketSlots<&Delegation> {
        let origin = &self.transaction.verification.delegation;
        match &self.forwarder {
            None | Some(ForwarderProof::LinkMac(_)) => PacketSlots::OriginOnly(origin),
            Some(ForwarderProof::Signature(forwarder)) => PacketSlots::Forwarded {
                origin,
                hop: &forwarder.delegation,
            },
        }
    }

    /// Full [`DelegatorAuthorization::Verify`] across every active delegation slot of this payload.
    pub(crate) const fn full_verification_slots(&self) -> PacketSlots<DelegatorAuthorization> {
        match &self.forwarder {
            None | Some(ForwarderProof::LinkMac(_)) => {
                PacketSlots::OriginOnly(DelegatorAuthorization::Verify)
            }
            Some(ForwarderProof::Signature(_)) => PacketSlots::Forwarded {
                origin: DelegatorAuthorization::Verify,
                hop: DelegatorAuthorization::Verify,
            },
        }
    }

    /// Authenticate any [`ForwarderProof::LinkMac`] carried by this payload against `keys` under
    /// `network_id`, returning the computed `transaction.signed_hash()` when a `LinkMac` was
    /// present so immediate follow-up verification does not hash the transaction data twice.
    /// No-op (`None`) for `None` or [`ForwarderProof::Signature`].
    pub(crate) fn authenticate_link_mac(
        &mut self,
        network_id: u32,
        keys: &LinkSessionKeys,
    ) -> Option<[u8; 32]> {
        let Some(ForwarderProof::LinkMac(mac)) = self.forwarder.as_mut() else {
            return None;
        };
        let signed_hash = self.transaction.signed_hash();
        let _ = mac.authenticate(network_id, &signed_hash, keys);
        Some(signed_hash)
    }

    /// Strip a link-local [`ForwarderProof::LinkMac`] before persisting `self` inside a
    /// third-party replicated [`crate::dht::entry::inbox::HeldMessage`] (where the holder's own
    /// public signature attests custody).
    pub(crate) fn strip_link_mac_for_storage(&mut self) {
        if matches!(self.forwarder, Some(ForwarderProof::LinkMac(_))) {
            self.forwarder = None;
        }
    }

    /// Deserializes a self-contained `MessagePayload` from the Rings wire encoding: a payload
    /// frame with both sessions inline.
    ///
    /// A frame that references a session or carries a link-MAC hop proof is meaningful only on the
    /// link that carried it, and is refused here; a link resolves such frames before they reach a
    /// `MessagePayload`.
    pub fn from_wire(data: &[u8]) -> Result<Self> {
        Self::from_wire_with_uncompressed_len(data).map(|(payload, _)| payload)
    }

    /// [`Self::from_wire`], together with the uncompressed wire frame length in bytes.
    pub(crate) fn from_wire_with_uncompressed_len(data: &[u8]) -> Result<(Self, usize)> {
        Self::from_wire_with_max_uncompressed_len(data, MAX_COMPRESSED_FRAME_WIRE_BYTES)
    }

    /// [`Self::from_wire_with_uncompressed_len`] bounded by `max_uncompressed_wire_bytes`.
    pub(crate) fn from_wire_with_max_uncompressed_len(
        data: &[u8],
        max_uncompressed_wire_bytes: usize,
    ) -> Result<(Self, usize)> {
        Self::from_wire_on_link_with_max_uncompressed_len(data, max_uncompressed_wire_bytes, None)
    }

    /// Decode a whole or reassembled payload frame, resolving [`ForwarderProof::LinkMac`] against
    /// `link_peer` when bound to a connection generation.
    pub(crate) fn from_wire_on_link_with_max_uncompressed_len(
        data: &[u8],
        max_uncompressed_wire_bytes: usize,
        link_peer: Option<Did>,
    ) -> Result<(Self, usize)> {
        match LinkFrame::from_wire_with_max_uncompressed_len(data, max_uncompressed_wire_bytes)? {
            (LinkFrame::Payload(frame), uncompressed_len) => {
                let payload = match link_peer {
                    Some(peer) => frame.into_inline_on_link(peer)?,
                    None => frame.into_self_contained()?,
                };
                Ok((payload, uncompressed_len))
            }
            (LinkFrame::Control(_), _) => Err(Error::LinkControlOutsideLink),
            (LinkFrame::Fragment(_), _) => Err(Error::InvalidChunkMessage),
        }
    }

    /// Serializes the `MessagePayload` into the self-contained Rings wire encoding: a payload
    /// frame with both sessions inline, valid on any link and outside one.
    pub fn to_wire(&self) -> Result<Bytes> {
        WirePayload::inline(self).to_wire()
    }

    /// Serialize `self` for a keyed link (`origin` inline, any `forwarder` projected to a
    /// `16`-byte `LinkMac` under `(network_id, keys)`), used by chunked transfers on keyed links.
    pub(crate) fn to_wire_on_keyed_link(
        &self,
        network_id: u32,
        keys: &LinkSessionKeys,
    ) -> Result<Bytes> {
        WirePayload::inline_with_link_mac(self, network_id, keys).to_wire()
    }

    /// The uncompressed length of [`Self::to_wire`], without allocating the wire buffer. A link
    /// may send fewer bytes (a referenced session is shorter than an inline one, and a
    /// compressible `DhtControl` or `Storage` frame travels as `FrameKind::CompressedPayload`),
    /// never more.
    pub(crate) fn wire_size(&self) -> Result<usize> {
        WirePayload::inline(self).wire_size()
    }

    /// Exact uncompressed wire length of `self` when transmitted over a keyed link (where any
    /// `forwarder` travels as `WireForwarder::LinkMac` with zero hop `Delegation`).
    pub(crate) fn wire_size_on_keyed_link(&self) -> Result<usize> {
        WirePayload::inline_keyed_link_sizing_view(self).wire_size()
    }

    /// Returns whether `local` is the relay destination of this payload.
    pub(crate) fn is_relay_destination_for(&self, local: Did) -> bool {
        self.relay.destination == local
    }

    /// Returns whether `local` should forward this payload to another node.
    pub(crate) fn should_forward_from(&self, local: Did) -> bool {
        !self.is_relay_destination_for(local)
    }

    /// Whether `relay.destination` obeys the destination binding of the carried message kind:
    /// every message that cannot undergo `reset_destination` must keep
    /// `relay.destination == transaction.destination`.
    pub(crate) fn relay_destination_matches_transaction(&self) -> bool {
        self.relay.destination == self.transaction.destination
            || (MessageKind::from_wire(&self.transaction.data)
                .is_ok_and(MessageKind::permits_destination_reset)
                && self
                    .transaction
                    .data::<Message>()
                    .is_ok_and(|message| message.permits_destination_reset()))
    }

    /// Verify both the immutable origin transaction and the current payload carrier.
    #[cfg(test)]
    pub(crate) fn verify_transaction_and_payload(&self, network_id: u32) -> bool {
        self.verify_transaction_and_payload_at(network_id, get_epoch_ms())
    }

    /// Verify both the immutable origin transaction and any forwarding carrier at `now_ms`.
    pub(crate) fn verify_transaction_and_payload_at(&self, network_id: u32, now_ms: u128) -> bool {
        self.verify_transaction_and_payload_under_at(
            network_id,
            now_ms,
            self.full_verification_slots(),
        )
    }

    /// The origin of this payload's transaction: the account that authorized the origin session
    /// and to which replies should be routed.
    pub fn origin(&self) -> Did {
        self.transaction.origin()
    }

    /// The peer that signed or MAC-authenticated the carrier envelope for the current hop (not
    /// necessarily the transaction's [`Self::origin`]).
    pub fn last_hop_signer(&self) -> Did {
        match &self.forwarder {
            Some(forwarder) => forwarder.hop_signer(),
            None => self.transaction.origin(),
        }
    }

    /// Verify the current hop's proof (`forwarder` when relayed, or the origin's
    /// `TRANSACTION_DOMAIN_TAG` proof when `forwarder` is `None`) at `at_ms`.
    pub fn verify_hop_at(&self, network_id: u32, at_ms: u128) -> bool {
        self.verify_hop_under_at(network_id, at_ms, DelegatorAuthorization::Verify)
    }

    /// Verify the current hop's proof as of now.
    #[cfg(test)]
    pub(crate) fn verify_hop(&self, network_id: u32) -> bool {
        self.verify_hop_at(network_id, get_epoch_ms())
    }

    /// Verify the current hop's proof at `at_ms` using `authorization`.
    pub(crate) fn verify_hop_under_at(
        &self,
        network_id: u32,
        at_ms: u128,
        authorization: DelegatorAuthorization,
    ) -> bool {
        match &self.forwarder {
            None => verify_message_under(&self.transaction, network_id, at_ms, authorization),
            Some(ForwarderProof::Signature(forwarder)) => {
                forwarder.delegation != self.transaction.verification.delegation
                    && forwarder.verify_live_under(
                        SigningDomain::new(PAYLOAD_DOMAIN_TAG, network_id),
                        &self.transaction.signed_hash(),
                        at_ms,
                        authorization,
                    )
            }
            Some(ForwarderProof::LinkMac(mac)) => {
                mac.hop_did() != self.transaction.origin()
                    && mac.verify_authenticated_at(
                        network_id,
                        &self.transaction.signed_hash(),
                        at_ms,
                    )
            }
        }
    }

    /// [`Self::verify_transaction_and_payload_at`] with each active slot's delegator authorization
    /// treated as `authorization` says: when `forwarder` is `None`, only the origin transaction
    /// signature is verified; when `forwarder` is `Some`, both the origin transaction and the
    /// distinct forwarding hop proof (`Signature` or authenticated `LinkMac`) are verified.
    pub(crate) fn verify_transaction_and_payload_under_at(
        &self,
        network_id: u32,
        now_ms: u128,
        authorization: PacketSlots<DelegatorAuthorization>,
    ) -> bool {
        self.verify_transaction_and_payload_with_hash_under_at(
            network_id,
            now_ms,
            authorization,
            None,
        )
    }

    /// [`Self::verify_transaction_and_payload_under_at`], reusing `precomputed_signed_hash` when
    /// the caller just computed `self.transaction.signed_hash()` for [`Self::authenticate_link_mac`]
    /// on the same immutable transaction.
    /// Verify the transaction and payload proofs at `now_ms` under `authorization`, returning the
    /// verified [`EstablishedDelegation`] witness for each active delegation slot on success.
    pub(crate) fn verify_transaction_and_payload_with_hash_under_at_witnesses(
        &self,
        network_id: u32,
        now_ms: u128,
        authorization: PacketSlots<DelegatorAuthorization>,
        precomputed_signed_hash: Option<[u8; 32]>,
    ) -> Option<PacketSlots<EstablishedDelegation>> {
        if !self.relay_destination_matches_transaction() {
            return None;
        }
        match (&self.forwarder, authorization) {
            (None, PacketSlots::OriginOnly(origin_auth)) => {
                let signed_hash =
                    precomputed_signed_hash.unwrap_or_else(|| self.transaction.signed_hash());
                let origin = self.transaction.verification.verify_live_under_witness(
                    SigningDomain::new(TRANSACTION_DOMAIN_TAG, network_id),
                    &signed_hash,
                    now_ms,
                    origin_auth,
                )?;
                Some(PacketSlots::OriginOnly(origin))
            }
            (Some(ForwarderProof::LinkMac(mac)), PacketSlots::OriginOnly(origin_auth)) => {
                if mac.hop_did() == self.transaction.origin() {
                    return None;
                }
                let signed_hash =
                    precomputed_signed_hash.unwrap_or_else(|| self.transaction.signed_hash());
                let origin = self.transaction.verification.verify_live_under_witness(
                    SigningDomain::new(TRANSACTION_DOMAIN_TAG, network_id),
                    &signed_hash,
                    now_ms,
                    origin_auth,
                )?;
                mac.verify_authenticated_at(network_id, &signed_hash, now_ms)
                    .then_some(PacketSlots::OriginOnly(origin))
            }
            (
                Some(ForwarderProof::Signature(forwarder)),
                PacketSlots::Forwarded {
                    origin: origin_auth,
                    hop: hop_auth,
                },
            ) => {
                if forwarder.delegation == self.transaction.verification.delegation {
                    return None;
                }
                let signed_hash =
                    precomputed_signed_hash.unwrap_or_else(|| self.transaction.signed_hash());
                let origin = self.transaction.verification.verify_live_under_witness(
                    SigningDomain::new(TRANSACTION_DOMAIN_TAG, network_id),
                    &signed_hash,
                    now_ms,
                    origin_auth,
                )?;
                let hop = forwarder.verify_live_under_witness(
                    SigningDomain::new(PAYLOAD_DOMAIN_TAG, network_id),
                    &signed_hash,
                    now_ms,
                    hop_auth,
                )?;
                Some(PacketSlots::Forwarded { origin, hop })
            }
            _ => None,
        }
    }

    /// Verify the transaction and payload proofs at `now_ms` under `authorization`, reusing
    /// `precomputed_signed_hash` when available.
    pub(crate) fn verify_transaction_and_payload_with_hash_under_at(
        &self,
        network_id: u32,
        now_ms: u128,
        authorization: PacketSlots<DelegatorAuthorization>,
        precomputed_signed_hash: Option<[u8; 32]>,
    ) -> bool {
        self.verify_transaction_and_payload_with_hash_under_at_witnesses(
            network_id,
            now_ms,
            authorization,
            precomputed_signed_hash,
        )
        .is_some()
    }
}

impl MessageVerificationExt for Transaction {
    const DOMAIN_TAG: DomainTag = TRANSACTION_DOMAIN_TAG;

    fn verification_data(&self) -> Result<Vec<u8>> {
        Ok(self.signed_hash().to_vec())
    }

    fn verification(&self) -> &MessageVerification {
        &self.verification
    }
}

impl Encoder for MessagePayload {
    fn encode(&self) -> Result<Encoded> {
        self.to_wire()?.encode()
    }
}

impl Decoder for MessagePayload {
    fn from_encoded(encoded: &Encoded) -> Result<Self> {
        let v: Bytes = encoded.decode()?;
        Self::from_wire(&v)
    }
}

/// Trait of PayloadSender
#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
pub trait PayloadSender {
    /// The authority that signs every payload this sender emits.
    fn message_signer(&self) -> MessageSigner<DelegateeKey>;

    /// Get access to DHT.
    fn dht(&self) -> Arc<PeerRing>;

    /// Whether `did` is a directly linked peer.
    fn is_connected(&self, did: Did) -> bool;

    /// Persistently reserve sender sequences of `class` for one final destination before
    /// signing. Each class has its own stream, because only a class lane preserves order.
    async fn reserve_transaction_sequences(
        &self,
        destination: Did,
        class: MessageCategory,
        count: NonZeroU64,
    ) -> Result<std::ops::RangeInclusive<u64>>;

    /// Send a message payload to a specified DID.
    async fn do_send_payload(&self, did: Did, payload: MessagePayload) -> Result<()>;

    /// The delivery decision at this node for a payload addressed to the node `destination`
    /// whose carrier is in `stage`: [`delivery_step`](crate::dht::delivery::delivery_step) over
    /// this node's view and direct links. No hop passes its aim except by one marked handoff,
    /// and a route that cannot continue ends here with
    /// [`Error::RelayDestinationUnreachable`] instead of spending its hop budget.
    fn next_hop_toward(&self, destination: Did, stage: RouteStage) -> Result<NextHop> {
        self.dht()
            .delivery_step(destination, stage, |peer| self.is_connected(peer))?
            .ok_or(Error::RelayDestinationUnreachable { destination })
    }

    /// Build a locally originated payload for `destination`: with [`Self::originate_through`],
    /// which it ends in, the only constructor of a transaction this node authors, other than a
    /// reply to a received request ([`Self::send_reply`], which authors both a report and a
    /// connect-signaling reply).
    ///
    /// The first hop is `next_hop` when the caller fixed it, otherwise the delivery decision;
    /// the transaction names this node's [`reply_via`](crate::dht::delivery::reply_via). When
    /// the hop is decided here, both come from one topology snapshot
    /// ([`origination`](crate::dht::delivery::origination)), as they do for a rerouted
    /// placement, which decides its hop itself and calls [`Self::originate_through`]. Every
    /// locally originated payload passes through one of the two, so the law "a node without a
    /// predecessor names its nearest linked successor" holds for all of them. That includes a
    /// manually signalled connection answer, which names the hint harmlessly: no report is ever
    /// sent for it, and its only reader is the peer it is sent to.
    async fn originate(
        &self,
        msg: Message,
        destination: Did,
        next_hop: Option<Did>,
    ) -> Result<MessagePayload> {
        let (hop, reply_via) = match next_hop {
            Some(peer) => (
                NextHop::toward(peer),
                self.dht().reply_via(|peer| self.is_connected(peer))?,
            ),
            None => {
                let origination = self
                    .dht()
                    .origination(destination, |peer| self.is_connected(peer))?;
                let hop = origination
                    .hop
                    .ok_or(Error::RelayDestinationUnreachable { destination })?;
                (hop, origination.reply_via)
            }
        };
        self.originate_through(msg, hop, destination, reply_via)
            .await
    }

    /// Build a locally originated payload for `destination` through the decided first `hop`,
    /// naming `reply_via`, after durably reserving its stream sequence: [`Self::originate`]
    /// once the hop is decided.
    async fn originate_through(
        &self,
        msg: Message,
        hop: NextHop,
        destination: Did,
        reply_via: Option<Did>,
    ) -> Result<MessagePayload> {
        let sequence = self.next_sequence(destination, &msg).await?;
        let signer = self.message_signer();
        MessagePayload::new_send_with_sequence(
            msg,
            signer.by_ref(),
            hop,
            destination,
            sequence,
            reply_via,
        )
    }

    /// Durably reserve the next sender sequence of `msg`'s class toward `destination`: the one
    /// sequence a transaction this node signs for `msg` carries.
    async fn next_sequence(&self, destination: Did, msg: &Message) -> Result<u64> {
        let class = MessageKind::from_message(msg).class();
        Ok(*self
            .reserve_transaction_sequences(destination, class, NonZeroU64::MIN)
            .await?
            .start())
    }

    /// Alias for `do_send_payload` that sets the next hop to `payload.relay.next_hop`.
    async fn send_payload(&self, payload: MessagePayload) -> Result<()> {
        self.do_send_payload(payload.relay.next_hop, payload).await
    }

    /// Send a message to a specified destination by specified next hop.
    async fn send_message_by_hop(
        &self,
        msg: Message,
        destination: Did,
        next_hop: Did,
    ) -> Result<uuid::Uuid> {
        let payload = self.originate(msg, destination, Some(next_hop)).await?;
        let tx_id = payload.transaction.tx_id;
        self.send_payload(payload).await?;
        Ok(tx_id)
    }

    /// Send a message to a specified destination.
    async fn send_message(&self, msg: Message, destination: Did) -> Result<uuid::Uuid> {
        let payload = self.originate(msg, destination, None).await?;
        let tx_id = payload.transaction.tx_id;
        self.send_payload(payload).await?;
        Ok(tx_id)
    }

    /// Send a direct message to a specified destination.
    async fn send_direct_message(&self, msg: Message, destination: Did) -> Result<uuid::Uuid> {
        self.send_message_by_hop(msg, destination, destination)
            .await
    }

    /// Send the report `msg` for the request carried by `payload`: a fresh payload routed to
    /// the request's origin under the same transaction id.
    ///
    /// A successor answer (`FindSuccessorReport`) starts in stage `(via reply_via, ⊥)` when
    /// the signed request names one; every other report routes straight toward the origin, so
    /// a request can reflect at most one bounded report toward the peer it names. The first
    /// stage depends on the signed request alone, never on the request's carrier. Connect
    /// signaling replies do not come here: they retrace the request's recorded path (#947).
    async fn send_report_message(&self, payload: &MessagePayload, msg: Message) -> Result<()> {
        let origin = payload.transaction.origin();
        let reply_via = payload
            .transaction
            .reply_via
            .filter(|_| msg.returns_through_reply_via());
        let hop = self.next_hop_toward(origin, RouteStage::replying_via(reply_via))?;
        self.send_report_message_via(payload, msg, hop).await
    }

    /// Send a report message back to `payload`'s origin through a pre-resolved `hop`, so callers
    /// that fence the forwarding hop's epoch use the exact same route decision for dispatch.
    async fn send_report_message_via(
        &self,
        payload: &MessagePayload,
        msg: Message,
        hop: NextHop,
    ) -> Result<()> {
        let origin = payload.transaction.origin();
        let relay = payload.relay.report(self.dht().did, origin, hop)?;
        self.send_reply(payload, relay, payload.transaction.tx_id, msg)
            .await
    }

    /// Send `msg` back to the origin of `request` under the fresh carrier `relay`, as a
    /// transaction `tx_id` this node signs: the common tail of every reply.
    async fn send_reply(
        &self,
        request: &MessagePayload,
        relay: MessageRelay,
        tx_id: uuid::Uuid,
        msg: Message,
    ) -> Result<()> {
        let origin = request.transaction.origin();
        let signer = self.message_signer();
        let sequence = self.next_sequence(origin, &msg).await?;
        let transaction = Transaction::new(origin, tx_id, sequence, None, msg, signer.by_ref())?;
        let payload = MessagePayload::new(transaction, signer.by_ref(), relay)?;
        self.send_payload(payload).await
    }

    /// Forward a payload message by relay.
    /// It just create a new payload, cloned data, resigned with session and send
    async fn forward_by_relay(&self, payload: &MessagePayload, relay: MessageRelay) -> Result<()> {
        let signer = self.message_signer();
        let new_pl = MessagePayload::new(payload.transaction.clone(), signer.by_ref(), relay)?;
        self.send_payload(new_pl).await
    }

    /// Forward a payload one hop on toward its relay destination.
    ///
    /// Connect signaling retracing a recorded path takes the path's return hop, which must be
    /// linked here (#947); no other message consults a path. Otherwise, with `next_hop = None`
    /// the hop is the delivery decision for the carrier's stage (see [`Self::next_hop_toward`]).
    /// A fixed `next_hop` is taken as given when `requires_storage_route` holds (e.g.
    /// `SyncEntriesWithSuccessor`), so `ChunkSendPermit::StorageSyncRoute` preserves the
    /// topology-proved hop, matching [`Self::originate`]; other messages take a direct link to
    /// `destination` when connected, carrying the stage unchanged.
    async fn forward_payload(&self, payload: &MessagePayload, next_hop: Option<Did>) -> Result<()> {
        let (local, destination) = (self.dht().did, payload.relay.destination);
        let message_kind = MessageKind::from_wire(&payload.transaction.data)?;
        let return_hop = if message_kind.carries_signaling_path() {
            payload
                .relay
                .linked_return_hop(|peer| self.is_connected(peer))?
        } else {
            None
        };
        let hop = match (return_hop, next_hop) {
            (Some(hop), _) => NextHop::new(hop, payload.relay.stage),
            (None, None) => self.next_hop_toward(destination, payload.relay.stage)?,
            (None, Some(_))
                if !message_kind.requires_storage_route() && self.is_connected(destination) =>
            {
                NextHop::new(destination, payload.relay.stage)
            }
            (None, Some(next_hop)) => NextHop::new(next_hop, payload.relay.stage),
        };
        let relay = payload.relay.forward(local, hop)?;
        self.forward_by_relay(payload, relay).await
    }

    /// Reset the destination to a secp DID, routing via a live intermediate hop when the target
    /// is not directly connected.
    async fn reset_destination(&self, payload: &MessagePayload, next_hop: Did) -> Result<()> {
        let hop = self.next_hop_toward(next_hop, RouteStage::TOWARD)?;
        let relay = payload
            .relay
            .reset_destination(next_hop)
            .forward(self.dht().did, hop)?;
        self.forward_by_relay(payload, relay).await
    }
}

#[cfg(test)]
pub mod test_payload;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod test_wire_goldens;
