//! The relay inbox: messages held for a peer while it is offline.
//!
//! Model: an application message addressed to `d` routes to `succ(d)`. When `d` has no
//! connection at all, `succ(d)` is responsible for the position `d` occupies but cannot deliver,
//! so it *holds* the message: it wraps the payload in a [`HeldMessage`] carrying its own
//! signature and the hold instant, and writes it into the carrier `inbox(d) = d + 1`
//! (arithmetic in `Z / 2^160`, kind [`EntryKind::RelayMessage`]) through the ordinary storage
//! write path. Relay carriers are placed by the ring geometry alone, at one key whatever the
//! configured redundancy, and in their own storage namespace, so a data topic parked at `d + 1`
//! (any node may name any position through an overwrite) never shadows the inbox kept for `d`.
//! The carrier is kept by its *holder* (`dht::relay_holder`), which replicates it to the other
//! *members* of the key down a chain, the next nodes after it that hold relay mail, `r` in all
//! (8 by default, #777): the holder is the first node at or after the
//! owner of `d + 1` (the node `n` with `d + 1 ∈ (n, succ(n)]`) that holds relay mail, a node
//! without a relay store declaring that it holds none. While `d` is offline the owner is `d`'s
//! predecessor and once `d` returns `d + 1 ∈ (d, succ(d)]` makes `d` itself the owner: the
//! storage repair pass of the old holder hands the carrier to the new one, `d` itself when it
//! keeps a relay store. `d` delivers its inbox through its inbound pipeline, reading it from its
//! own store or fetching it from its holder, and tombstones the delivered elements at the holder.
//!
//! Only [`Message::CustomMessage`] is held; every other message class (control, storage, E2E
//! frames) is forwarded as before and lost at a dead end, which is the pre-existing behaviour.
//!
//! Witness: the kind of an entry is a peer-declared wire field, so the inbox policy (longer
//! retention than a data topic, a writer restricted to one node) is safe only because every
//! element is verifiable by whoever stores it. An element is admissible iff, as an
//! [`Entry`] element, it decodes as a [`HeldMessage`] whose payload is a `CustomMessage`
//! addressed to `inbox_destination(entry.did)`, whose hold instant is not ahead of the
//! receiver's clock, whose holder signature verifies inside the receiver's overlay, and whose
//! payload verifies *as of the hold instant*: both inner proofs were live then and both inner
//! sessions were authorized then. Judging the payload at the hold instant keeps admissibility
//! monotone in time (a sender's session expiring later does not unverify a held message) and
//! bounds replay: a holder can only hold a message inside its sender's own proof lifetime.
//!
//! Authority (checked by the shell, which knows who is writing): a fresh hold is admitted only
//! from a node the holder's view admits as responsible for `d` (the node it routes `d` to, itself
//! for `d ∈ (pred, self]`, or a storage-less node at or after `d` on the run behind it), only
//! while the held message's sender proof is still live by the holder's clock (so the hold instant
//! a holder signs cannot lie about the past), a relocation of the carrier only from a node that
//! holds relay mail, as an ownership hand-off of a key the receiver is a member of, a copy only
//! from another member of the key, and a removal only from `d`; a relay carrier is fetched by its
//! recipient alone, from any member, and never cached. Removal is per element by the add dot the
//! recipient holds, as a covering remove of that payload up to that dot (every hold of one
//! payload is the same hold), never by a reset floor, so a message the recipient has not seen
//! is never dropped by a removal it did not issue.
//!
//! Both "responsible for `d`" (the writer's `(pred, self]`) and "routes `d` to" (the holder's
//! successor list) are projections of failure detection: while a holder still lists the departed
//! `d` as its head, it routes `d` to `d` and refuses the hold, and the message is lost as it was
//! before the inbox existed. The window closes when the holder retires `d`. A writer whose view
//! names no holder (no node from the owner to the end of its successor list holds relay mail)
//! refuses the hold itself, with `RelayHolderUnavailable`.

use std::borrow::Borrow;

use bytes::Bytes;
use serde::Deserialize;
use serde::Serialize;

use super::Entry;
use super::EntryDot;
use super::EntryKind;
use super::EntryOperation;
use crate::consts::MAX_RELAY_INBOX_TTL_MS;
use crate::consts::TS_OFFSET_TOLERANCE_MS;
use crate::delegation::DelegateeKey;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::spent_at;
use crate::message::DomainTag;
use crate::message::Message;
use crate::message::MessageCategory;
use crate::message::MessagePayload;
use crate::message::MessageSigner;
use crate::message::MessageVerification;
use crate::message::MessageVerificationExt;

/// The message family of a holder's signature over a held payload.
pub(crate) const HELD_MESSAGE_DOMAIN_TAG: DomainTag =
    crate::domain_tag!("rings-core:relay-inbox:held-message");

/// `H_I`, the relay hold horizon (load-bounds paper, Def. 3): a held message retires
/// `MAX_RELAY_INBOX_TTL_MS` after its hold instant, the longest any carrier is kept.
pub(crate) const RELAY_HOLD_HORIZON_MS: u128 = MAX_RELAY_INBOX_TTL_MS as u128;

/// The relay-inbox carrier of `destination`: the ring position just after it.
pub(crate) fn inbox_key(destination: Did) -> Did {
    destination + Did::from(1u32)
}

/// The peer an inbox carrier is kept for; the inverse of [`inbox_key`].
pub(crate) fn inbox_destination(inbox: Did) -> Did {
    inbox - Did::from(1u32)
}

/// One element of a relay inbox: an application payload together with its holder's attestation.
///
/// Invariant (established by [`HeldMessage::hold`], re-derived by [`Entry`] admission): `holder`
/// signs the canonical encoding of `payload` under [`HELD_MESSAGE_DOMAIN_TAG`]; its timestamp is
/// the instant the holder received the payload.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldMessage {
    /// The application payload as it reached the holder.
    pub(crate) payload: MessagePayload,
    /// The holder's signature; `ts_ms` is the hold instant.
    pub(crate) holder: MessageVerification,
}

impl MessageVerificationExt for HeldMessage {
    const DOMAIN_TAG: DomainTag = HELD_MESSAGE_DOMAIN_TAG;

    fn verification_data(&self) -> Result<Vec<u8>> {
        rings_codec::serialize(&self.payload).map_err(Error::CodecSerialize)
    }

    fn verification(&self) -> &MessageVerification {
        &self.holder
    }
}

impl HeldMessage {
    /// This held message as an inbox element: its wire encoding.
    pub(crate) fn to_element(&self) -> Result<Bytes> {
        rings_codec::serialize(self)
            .map(Bytes::from)
            .map_err(Error::CodecSerialize)
    }

    /// The held message an inbox element encodes.
    pub(crate) fn from_element(element: &[u8]) -> Result<Self> {
        rings_codec::deserialize(element).map_err(Error::CodecDeserialize)
    }

    /// Hold `payload` under `holder`'s authority at the instant `held_at_ms`.
    pub(crate) fn hold(
        mut payload: MessagePayload,
        holder: MessageSigner<impl Borrow<DelegateeKey>>,
        held_at_ms: u128,
    ) -> Result<Self> {
        payload.strip_link_mac_for_storage();
        let data = rings_codec::serialize(&payload).map_err(Error::CodecSerialize)?;
        Ok(Self {
            holder: holder.sign_at(HELD_MESSAGE_DOMAIN_TAG, &data, held_at_ms)?,
            payload,
        })
    }

    /// Whether this hold is past the relay hold horizon at `now_ms`, `t ≥ h + H_I` (pure).
    ///
    /// Law: the witness bounds the hold instant by the sender's proof, `h ≤ ts + ttl`, so a
    /// transaction is delivered out of an inbox only while `t < ts + ttl + H_I`, however its
    /// hold was written; the receiver's replay horizon `ι(Application)` covers that
    /// (`message::replay::admission`).
    pub(crate) fn is_retired_at(&self, now_ms: u128) -> bool {
        now_ms >= self.held_at_ms().saturating_add(RELAY_HOLD_HORIZON_MS)
    }

    /// The node that held the payload.
    pub(crate) fn holder(&self) -> Did {
        self.signer()
    }

    /// The instant the holder received the payload.
    pub(crate) const fn held_at_ms(&self) -> u128 {
        self.holder.ts_ms as u128
    }

    /// The element witness (see the module documentation).
    ///
    /// Pre: `now_ms` is the receiver's clock and `network_id` its overlay.
    /// Post: `Ok(())` implies the payload is a [`Message::App`] whose transaction and relay are
    /// both addressed to `destination` (so its recipient has nothing to forward), the
    /// hold instant is at most `now_ms + TS_OFFSET_TOLERANCE_MS`, the holder signature verifies
    /// inside `network_id` as of the hold instant, and the payload's transaction and hop
    /// signatures verify inside `network_id` as of the hold instant.
    pub(crate) fn validate_witness(
        &self,
        destination: Did,
        now_ms: u128,
        network_id: u32,
    ) -> Result<()> {
        if self.payload.transaction.destination != destination
            || self.payload.relay.destination != destination
        {
            return Err(Error::RelayMessageNotAddressedToInbox);
        }
        if !matches!(self.payload.transaction.data::<Message>()?, Message::App(_)) {
            return Err(Error::RelayMessageNotCustom);
        }
        let held_at_ms = self.held_at_ms();
        if held_at_ms > now_ms.saturating_add(TS_OFFSET_TOLERANCE_MS) {
            return Err(Error::RelayMessageHeldAheadOfClock);
        }
        if !self.verify_at(network_id, held_at_ms) {
            return Err(Error::RelayMessageUnverifiable);
        }
        if !self
            .payload
            .verify_transaction_and_payload_at(network_id, held_at_ms)
        {
            return Err(Error::RelayMessageHeldOutsideSenderProof);
        }
        Ok(())
    }
}

/// Whether `error`, from the element witness, refuses an element for good: it does not decode,
/// or its witness fails on anything but the clock gate, which an element passes once the
/// judging clock catches up. Such an element exists only in a store written under another
/// codec or witness of [`HeldMessage`], [`MessagePayload`] or [`Message`], which the operator
/// clears on such a cutover; it is logged at `warn`, never retired or repaired.
pub(crate) fn is_lasting_witness_failure(error: &Error) -> bool {
    matches!(
        error,
        Error::CodecDeserialize(_)
            | Error::RelayMessageNotAddressedToInbox
            | Error::RelayMessageNotCustom
            | Error::RelayMessageUnverifiable
            | Error::RelayMessageHeldOutsideSenderProof
    )
}

/// Decode one inbox element and check its witness.
fn verified_element(
    element: &Bytes,
    destination: Did,
    now_ms: u128,
    network_id: u32,
) -> Result<HeldMessage> {
    let held = HeldMessage::from_element(element)?;
    held.validate_witness(destination, now_ms, network_id)?;
    Ok(held)
}

impl Entry {
    /// The inbox delta holding one message for its destination.
    ///
    /// Post: `result.did = inbox_key(destination)` and the single element is `held` in wire
    /// encoding, so the storage owner re-derives the witness from the element alone.
    pub(crate) fn inbox_delta(held: &HeldMessage) -> Result<Self> {
        Ok(Self::new(
            inbox_key(held.payload.transaction.destination),
            vec![held.to_element()?],
            EntryKind::RelayMessage,
        ))
    }

    /// Every element of this relay carrier, decoded and witnessed, in carrier order; and the
    /// carrier shape a relay carrier must keep: no reset floor, because removal is by dot only,
    /// and no more elements than the inbox keeps.
    ///
    /// Pre: `self.kind == EntryKind::RelayMessage`.
    pub(crate) fn witnessed_inbox_elements(
        &self,
        now_ms: u128,
        network_id: u32,
    ) -> Result<Vec<HeldMessage>> {
        if self.crdt.register.is_some()
            || !self.crdt.co_registers.is_empty()
            || !self.crdt.co_dots.is_empty()
            || !self.crdt.proofs.is_empty()
        {
            return Err(Error::RelayInboxRegisterNotAllowed);
        }
        // Every element costs signature verifications; a delta the inbox could not keep is
        // refused before the first one. (A data topic caps at materialization instead: its
        // elements cost nothing to admit.)
        if self.data.len() > self.kind.max_data_len() {
            return Err(Error::RelayInboxDeltaExceedsCapacity);
        }
        let destination = inbox_destination(self.did);
        self.data
            .iter()
            .map(|element| verified_element(element, destination, now_ms, network_id))
            .collect()
    }

    /// The element witness over every element of a relay carrier.
    pub(super) fn validate_inbox_witness(&self, now_ms: u128, network_id: u32) -> Result<()> {
        self.witnessed_inbox_elements(now_ms, network_id).map(drop)
    }

    /// Every element of this stored inbox that decodes, in carrier order, each with the add dot
    /// that retires it once delivered. Decoding names an element (its transaction) without
    /// verifying it: a drain verifies only the elements it has not handed over yet
    /// ([`InboxElement::is_deliverable_at`]). An element that does not decode is logged at
    /// `warn` and skipped, never retired or repaired: it exists only in a store written under
    /// another codec of [`HeldMessage`], which the operator clears on such a cutover.
    ///
    /// Pre: `self` is the materialized stored carrier, so `data` and `crdt.dots` align.
    pub(crate) fn stored_inbox_elements(&self) -> Vec<InboxElement> {
        let destination = inbox_destination(self.did);
        self.data
            .iter()
            .zip(self.crdt.dots.iter().copied())
            .filter_map(|(element, dot)| match HeldMessage::from_element(element) {
                Ok(held) => Some(InboxElement {
                    dot,
                    destination,
                    held,
                }),
                Err(error) => {
                    tracing::warn!(
                        %destination,
                        ?dot,
                        error = ?error,
                        "relay inbox element does not decode; it stays stored"
                    );
                    None
                }
            })
            .collect()
    }

    /// The relay hold horizon projection at `now_ms` (load-bounds paper, Def. 3): every
    /// element whose hold is past `h + H_I` is dropped with its dot.
    ///
    /// Law: the predicate reads the element alone (its signed hold instant, never its dot), so
    /// the projection commutes with join and the carrier stays a lattice; an element is
    /// projected out, never refused, so a carrier holding an old element stays admissible. An
    /// element that does not decode is kept, as every other path keeps it.
    ///
    /// Pre: `self` is a materialized relay carrier, so `data` and `crdt.dots` align.
    /// Post: identity, without copying, when no element is past the horizon.
    pub(crate) fn holds_retired_at(self, now_ms: u128) -> Self {
        let retired = |element: &Bytes| {
            HeldMessage::from_element(element).is_ok_and(|held| held.is_retired_at(now_ms))
        };
        if !self.data.iter().any(retired) {
            return self;
        }
        let (data, dots) = self
            .data
            .into_iter()
            .zip(self.crdt.dots)
            .filter(|(element, _)| !retired(element))
            .unzip();
        Self {
            data,
            crdt: super::EntryCrdt { dots, ..self.crdt },
            ..self
        }
    }

    /// The removal delta of this carrier naming `dots`.
    pub(crate) fn removal_of(&self, dots: impl IntoIterator<Item = EntryDot>) -> Entry {
        let mut removal = Self::new(self.did, Vec::new(), EntryKind::RelayMessage);
        removal.crdt.dots = dots.into_iter().collect();
        removal
    }
}

/// One stored inbox element: its add dot, the peer it is kept for, and the held message it
/// decodes to.
#[derive(Debug)]
pub(crate) struct InboxElement {
    /// The add dot of the element in the stored carrier.
    pub(crate) dot: EntryDot,
    /// The peer the carrier is kept for: the recipient.
    destination: Did,
    /// The held message.
    pub(crate) held: HeldMessage,
}

/// Complete signed transaction identity used to track relay inbox consumption (#1208).
///
/// Keying consumption by `(stream, sequence, digest)` instead of the caller-chosen `tx_id: Uuid`
/// ensures that two distinct signed transactions sharing a UUID never alias in flight tracking.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RelayTransactionId {
    /// Destination-scoped stream identity `(network_id, origin_account, destination, class)`.
    pub(crate) stream: crate::message::StreamKey,
    /// Sequence number within `stream`.
    pub(crate) sequence: u64,
    /// Canonical digest of the exact signed [`crate::message::Transaction`].
    pub(crate) digest: crate::message::TransactionDigest,
}

impl RelayTransactionId {
    /// Derive the complete signed transaction identity of `transaction` in `network_id`.
    pub(crate) fn of(transaction: &crate::message::Transaction, network_id: u32) -> Result<Self> {
        Ok(Self {
            stream: transaction.stream_key(network_id)?,
            sequence: transaction.sequence,
            digest: transaction.digest()?,
        })
    }
}

impl InboxElement {
    /// The transaction UUID of the held payload (for diagnostic logging).
    pub(crate) fn tx_id(&self) -> uuid::Uuid {
        self.held.payload.transaction.tx_id
    }

    /// Complete signed transaction identity of the held payload, which names the element across
    /// drain passes (#1208).
    pub(crate) fn relay_id(&self, network_id: u32) -> Option<RelayTransactionId> {
        RelayTransactionId::of(&self.held.payload.transaction, network_id).ok()
    }

    /// The instant from which no carrier delivers this element's transaction again (pure): its
    /// [`spent_at`] by the widest delivery horizon, `ι(Application)`.
    ///
    /// Law: no copy of the element, under any hold, is deliverable from this instant on (the law
    /// of [`HeldMessage::is_retired_at`], `t < ts + ttl + H_I`), and it is no earlier than the
    /// instant its relay custody entry expires, whatever the transaction's class.
    pub(crate) fn spent_at_ms(&self) -> u128 {
        let proof = &self.held.payload.transaction.verification;
        spent_at(MessageCategory::Application, proof.ts_ms, proof.ttl_ms)
    }

    /// Whether the recipient may deliver this element at `now_ms`: never past the relay element
    /// horizon, which every read projects out anyway ([`Entry::holds_retired_at`]).
    ///
    /// Law: every stored element passed the witness when it was admitted (the hold write law or
    /// a hand-off's admission), and the witness is judged as of the hold instant, so it holds
    /// at every later check except for the clock gate: an element held ahead of `now_ms + σ`
    /// fails only until this clock catches up, as after the clock steps back, and waits for a
    /// later pass. Any other failure is lasting ([`is_lasting_witness_failure`]): it is logged
    /// at `warn` and the element stays, never retired or repaired.
    pub(crate) fn is_deliverable_at(&self, now_ms: u128, network_id: u32) -> bool {
        if self.held.is_retired_at(now_ms) {
            return false;
        }
        match self
            .held
            .validate_witness(self.destination, now_ms, network_id)
        {
            Ok(()) => true,
            Err(Error::RelayMessageHeldAheadOfClock) => false,
            Err(error) => {
                tracing::warn!(
                    destination = %self.destination,
                    tx_id = %self.tx_id(),
                    error = ?error,
                    "relay inbox element fails its witness; it stays stored"
                );
                false
            }
        }
    }
}

impl EntryOperation {
    /// Whether every element of this hold still carries a live sender proof at `now_ms`, as the
    /// holder's write law requires (`RelayMessageHoldStale`): past that, no holder takes it.
    pub(crate) fn hold_is_live_at(&self, now_ms: u128) -> bool {
        self.entry().data.iter().all(|element| {
            HeldMessage::from_element(element)
                .is_ok_and(|held| held.payload.transaction.verification.is_live_at(now_ms))
        })
    }

    /// The write law of a relay-carrier operation issued by `writer` at the holder's clock
    /// `now_ms`: a hold (`Extend`) only from a node the holder's view admits as responsible for
    /// the destination (`admitted`, see `dht::relay_holder::HoldAuthority`), every element held
    /// by that node, and held while its sender's proof is still live by the holder's own clock;
    /// a remote removal (`Tombstone`) only from the recipient; no other operation.
    ///
    /// The freshness bound is what makes the hold instant honest: the holder signs it, so the
    /// witness alone would let a holder judge an old message at a time of its choosing. Judged
    /// once here at the write, it bounds replay by the sender's proof lifetime; relocation and
    /// delivery then judge as of the recorded instant, which keeps them monotone in time.
    ///
    /// Post: `Ok(())` implies the carried entry passed the element witness; authority is judged
    /// before any signature is verified, so a stranger costs the holder no verification.
    pub(crate) fn validate_inbox_write(
        &self,
        writer: Did,
        admitted: bool,
        now_ms: u128,
        network_id: u32,
    ) -> Result<()> {
        match self {
            EntryOperation::Extend(entry) => {
                if !admitted {
                    return Err(Error::RelayMessageHolderNotResponsible);
                }
                for held in entry.witnessed_inbox_elements(now_ms, network_id)? {
                    if held.holder() != writer {
                        return Err(Error::RelayMessageHolderNotResponsible);
                    }
                    if !held.payload.transaction.verification.is_live_at(now_ms) {
                        return Err(Error::RelayMessageHoldStale);
                    }
                }
                Ok(())
            }
            EntryOperation::Tombstone(entry) => {
                if writer != inbox_destination(entry.did) {
                    return Err(Error::RelayInboxWriterNotRecipient);
                }
                entry.validate_inbox_witness(now_ms, network_id)
            }
            EntryOperation::Overwrite(_) => Err(Error::RelayInboxOperationNotAllowed),
        }
    }
}
