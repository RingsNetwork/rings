//! The frames one link carries, and the delegation references inside them.
//!
//! A [`MessagePayload`] is self-contained: its origin transaction embeds the origin [`Delegation`],
//! and any intermediate forwarding proof embeds the current hop's [`Delegation`]. On a link that is
//! redundant, because the same few delegations sign every frame for the lifetime of the connection.
//! The wire form therefore carries, in each active session slot, a [`DelegationRef`], and factors
//! routing into [`PacketRoute`]:
//!
//! ```text
//!   DelegationRef   = Inline(Delegation) + Digest(DelegationDigest)
//!   PacketSlots<T>  = OriginOnly(T) + Forwarded { origin: T, hop: T }
//!   PacketRoute     = Direct + OriginRouted(WireRelay) + Forwarded { relay, forwarder }
//!
//!   view    : MessagePayload × PacketSlots<DelegationRef> → WirePayload      (borrowing, no copy)
//!   resolve : WirePayload × (DelegationRef → E + Delegation) → E + MessagePayload   (by move)
//! ```
//!
//! Law (round trip): for every canonical `p` and every choice of references `r` with
//! `ρ(r_slot) = p.session(slot)`, `resolve(decode(encode(view(p, r))), ρ) = p`. A digest is the
//! content address of the session it replaces, so the resolved payload is the value that would
//! have travelled inline: what is verified, attributed, and digested does not depend on how a
//! slot was encoded. Neither signature covers the delegation slot (both sign the transaction
//! hash), so re-encoding a slot per link leaves the origin's signature intact. A locally
//! originated packet (`forwarder == None`) carries no second signature at all, and a 1-hop direct
//! packet (`PacketRoute::Direct`) carries zero carrier fields as well (#1369).
//!
//! A frame is either a payload or a [`LinkControl`]; the two are told apart by the kind in the
//! frame header (`frame`), read with the wire version before any decoding. A control frame is
//! unsigned: it is meaningful only on the authenticated edge it
//! arrives on, and a digest names a value rather than asserting one. The link is treated as a
//! datagram link: control frames and payload frames may arrive in any order or not at all, and
//! every control frame is idempotent, so a duplicate changes nothing: a stale `Known` never
//! shortens the lease held, and a stale `Unknown` costs only inline frames until the next
//! lease (see the laws of `swarm::session_link`).

use std::borrow::Cow;

use bytes::Bytes;
use rings_transport::core::transport::MAX_CHANNEL_MESSAGE_SIZE;
use serde::Deserialize;
use serde::Serialize;

use super::frame::frame_bytes;
use super::frame::split_frame;
use super::frame::FrameKind;
use super::frame::FRAME_HEADER_LEN;
use super::ForwarderProof;
use super::LinkMacProof;
use super::MessagePayload;
use super::Transaction;
use crate::delegation::Delegation;
use crate::delegation::DelegationDigest;
use crate::delegation::DelegatorAuthorization;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;
use crate::message::protocols::MessageRelay;
use crate::message::protocols::MessageVerification;
use crate::message::MessageCategory;
use crate::message::MessageKind;
use crate::swarm::link_crypto::LinkSessionKeys;
use crate::swarm::link_crypto::LINK_HOP_MAC_BYTES;

/// Hard upper bound on the uncompressed `WirePayload` body of a
/// [`FrameKind::CompressedPayload`] frame (#1280).
///
/// Decompression allocates at most this ceiling before reading untrusted LZ4 tokens
/// (`lz4_flex::block::decompress`), defending against decompression bombs without relying on an
/// attacker-controlled size prefix.
pub(crate) const MAX_COMPRESSED_PAYLOAD_BYTES: usize = MAX_CHANNEL_MESSAGE_SIZE;

/// Upper bound on the uncompressed wire length (`FRAME_HEADER_LEN + body`) of a
/// [`FrameKind::CompressedPayload`] frame.
pub(crate) const MAX_COMPRESSED_FRAME_WIRE_BYTES: usize =
    FRAME_HEADER_LEN + MAX_COMPRESSED_PAYLOAD_BYTES;

/// Pre-shared compile-time protocol dictionary for [`FrameKind::CompressedPayload`] (#1282, #1291).
///
/// Contains canonical WebRTC SDP boilerplate lines, ICE candidate tokens, Rings delegation domain
/// tags, common endpoint URI prefixes, and canonical zero-run padding as pure static byte data so
/// even the first occurrence inside a small `DhtControl` or `Storage` frame matches against the
/// static dictionary window.
pub(crate) const WIRE_COMPRESSION_DICT: &[u8] = concat!(
    "v=0\r\no=- ",
    " 0 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n",
    "a=group:BUNDLE 0\r\na=msid-semantic: WMS\r\n",
    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\n",
    "a=ice-ufrag:",
    "\r\na=ice-pwd:",
    "\r\na=ice-options:trickle\r\n",
    "a=fingerprint:sha-256 ",
    "\r\na=setup:actpass\r\na=setup:active\r\na=setup:passive\r\n",
    "a=mid:0\r\na=sctp-port:5000\r\na=max-message-size:65536\r\n",
    "a=candidate:",
    " 1 udp 2130706431 ",
    " 1 tcp 1518280447 ",
    " typ host generation 0\r\n",
    " typ srflx raddr 0.0.0.0 rport 0 generation 0\r\n",
    " typ relay raddr 0.0.0.0 rport 0 generation 0\r\n",
    "rings-delegation-v2\nsecp256k1\n0x",
    "rings-delegation-v2\ned25519\n0x",
    "rings-delegation-v2\nbls12381\n0x",
    "rings-core:message-verification:transaction",
    "rings-core:message-verification:payload",
    "https://",
    "http://",
    "wss://",
    "ws://",
    "quic://",
    "127.0.0.1:",
    "0.0.0.0:",
    "\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
)
.as_bytes();

/// Compile-time invariant: [`WIRE_COMPRESSION_DICT`] is non-empty and fits within a single 64 KiB
/// LZ4 history window (`u16::MAX + 1`), ensuring every dictionary byte is addressable by a 16-bit
/// LZ4 match offset.
const _: () = assert!(
    !WIRE_COMPRESSION_DICT.is_empty() && WIRE_COMPRESSION_DICT.len() <= 64 * 1024,
    "WIRE_COMPRESSION_DICT must fit within a single 64 KiB LZ4 history window",
);

pub(crate) use super::forwarder::PacketSlots;

/// What a delegation slot holds on the wire.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) enum DelegationRef<'a> {
    /// The delegation itself: the receiver learns it from this frame.
    Inline(Cow<'a, Delegation>),
    /// The content address of a session this link already carried inline.
    Digest(DelegationDigest),
}

impl DelegationRef<'_> {
    /// `session` inline, borrowed for the frame being built.
    pub(crate) const fn inline(session: &Delegation) -> DelegationRef<'_> {
        DelegationRef::Inline(Cow::Borrowed(session))
    }
}

/// How a slot travelled: the shape of a [`DelegationRef`] without its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotEncoding {
    /// The session was carried inline.
    Inline,
    /// The session was carried as its digest.
    Referenced,
}

impl SlotEncoding {
    /// How a receiver treats the delegator authorization of a slot that travelled this way.
    ///
    /// Law (Leased authority): a referenced slot resolves only against the receiver's lessor
    /// table of the link, and every entry of that table was leased by `admit_verified` from a
    /// frame that verified, the delegator's signature over that exact delegation included. So a
    /// referenced slot's delegator authorization is established, and only its expiry and the
    /// delegatee's signature remain to check (#1089). An inline slot is verified in full.
    pub(crate) const fn delegator_authorization(self) -> DelegatorAuthorization {
        match self {
            Self::Inline => DelegatorAuthorization::Verify,
            Self::Referenced => DelegatorAuthorization::Established,
        }
    }
}

impl DelegationRef<'_> {
    /// How this slot travelled.
    pub(crate) const fn encoding(&self) -> SlotEncoding {
        match self {
            Self::Inline(_) => SlotEncoding::Inline,
            Self::Digest(_) => SlotEncoding::Referenced,
        }
    }

    /// The digest this slot references, if it travelled by reference.
    pub(crate) const fn digest(&self) -> Option<DelegationDigest> {
        match self {
            Self::Inline(_) => None,
            Self::Digest(digest) => Some(*digest),
        }
    }
}

/// The wire form of a [`MessageVerification`]: the proof with its delegation slot as a reference.
#[derive(Deserialize, Serialize)]
pub(crate) struct WireVerification<'a> {
    /// The delegation slot.
    delegation: DelegationRef<'a>,
    /// The proof's lifetime stamp, in the clear whether or not the slot is resolved.
    ttl_ms: u64,
    /// The proof's creation stamp in Unix epoch milliseconds.
    ts_ms: u64,
    /// The delegatee signature.
    sig: Cow<'a, [u8]>,
}

/// Compact wire form of [`MessageRelay`] (#1315): elides `destination` when it equals
/// `transaction.destination` (saving 20 bytes on all non-reset frames) and elides `next_hop` when
/// it equals `relay.destination` (saving another 20 bytes on every direct or final-hop frame).
#[derive(Deserialize, Serialize)]
pub(crate) struct WireRelay<'a> {
    /// `None` when `relay.destination == transaction.destination`.
    redirected_destination: Option<Did>,
    /// `None` when `relay.next_hop == relay.destination`.
    intermediate_next_hop: Option<Did>,
    /// See [`MessageRelay::hop_budget`].
    hop_budget: crate::message::HopBudget,
    /// See [`MessageRelay::stage`].
    stage: crate::dht::delivery::RouteStage,
    /// See [`MessageRelay::path`].
    path: Option<Cow<'a, crate::message::SignalingPath>>,
}

/// Wire representation of a forwarding hop's authentication proof inside [`PacketRoute::Forwarded`]
/// (`#1369`, `#1402`).
#[derive(Deserialize, Serialize)]
pub(crate) enum WireForwarder<'a> {
    /// Public delegatee signature (`PAYLOAD_DOMAIN_TAG`) and hop [`DelegationRef`].
    Signature(Box<WireVerification<'a>>),
    /// Keyed-link `16`-byte symmetric `HMAC-SHA256-128` hop proof (`hop_did` is elided on the wire
    /// and filled from the authenticated link peer on resolution).
    LinkMac {
        /// Proof time-to-live in milliseconds.
        ttl_ms: u64,
        /// Proof creation timestamp in Unix epoch milliseconds.
        ts_ms: u64,
        /// Truncated `16`-byte `HMAC-SHA256-128` authentication tag.
        tag: [u8; LINK_HOP_MAC_BYTES],
    },
}

/// Canonical wire routing and forwarding-hop proof of a [`WirePayload`] (#1369, #1402).
///
/// Tightness law:
/// - `Direct` encodes every origin-emitted 1-hop packet whose carrier equals the canonical direct
///   carrier (`destination == next_hop == transaction.destination`, `hop_budget == HopBudget::MAX`,
///   `stage == RouteStage::TOWARD`, `path == None`, `forwarder == None`) in a single tag byte.
/// - `OriginRouted` encodes every remaining origin-emitted packet (`forwarder == None` with a
///   non-default carrier, such as multi-hop Hop 0, `reply_via`, or a connect `SignalingPath`);
///   decoding rejects `OriginRouted` when its carrier equals the `Direct` default.
/// - `Forwarded` encodes every packet forwarded by a distinct intermediate relay (`Signature` on
///   unkeyed/off-link contexts, or `LinkMac` on keyed links).
#[derive(Deserialize, Serialize)]
pub(crate) enum PacketRoute<'a> {
    /// 1-hop direct packet emitted by `origin` to `transaction.destination` with zero carrier or
    /// hop-signature bytes.
    Direct,
    /// Origin-emitted packet (`forwarder == None`) carrying a non-default [`WireRelay`].
    OriginRouted(WireRelay<'a>),
    /// Forwarded packet authenticated by a distinct intermediate relay (`forwarder != origin`).
    Forwarded {
        /// Compact relay carrier for the current hop.
        relay: WireRelay<'a>,
        /// Forwarding hop's `Signature` or `LinkMac` proof.
        forwarder: WireForwarder<'a>,
    },
}

/// The wire form of a [`Transaction`].
#[derive(Deserialize, Serialize)]
struct WireTransaction<'a> {
    /// See [`Transaction::destination`].
    destination: Did,
    /// See [`Transaction::tx_id`].
    tx_id: uuid::Uuid,
    /// See [`Transaction::sequence`].
    sequence: u64,
    /// See [`Transaction::reply_via`].
    reply_via: Option<Did>,
    /// See [`Transaction::data`].
    data: Cow<'a, [u8]>,
    /// The origin's proof.
    verification: WireVerification<'a>,
}

/// The wire form of a [`MessagePayload`]: each active delegation slot a [`DelegationRef`]. Borrowed
/// when built by [`Self::view`], owned when decoded.
#[derive(Deserialize, Serialize)]
pub(crate) struct WirePayload<'a> {
    /// The origin's transaction.
    transaction: WireTransaction<'a>,
    /// Canonical route and optional forwarding-hop proof.
    route: PacketRoute<'a>,
}

impl<'a> WireVerification<'a> {
    /// View `verification` with `session` in its slot.
    fn view(verification: &'a MessageVerification, delegation: DelegationRef<'a>) -> Self {
        Self {
            delegation,
            ttl_ms: verification.ttl_ms,
            ts_ms: verification.ts_ms,
            sig: Cow::Borrowed(verification.sig.as_slice()),
        }
    }

    /// The self-contained proof, with its slot resolved by `resolve`.
    fn resolve<E>(
        self,
        resolve: &mut impl FnMut(DelegationRef<'a>) -> std::result::Result<Delegation, E>,
    ) -> std::result::Result<MessageVerification, E> {
        let Self {
            delegation,
            ttl_ms,
            ts_ms,
            sig,
        } = self;
        Ok(MessageVerification {
            delegation: resolve(delegation)?,
            ttl_ms,
            ts_ms,
            sig: sig.into_owned(),
        })
    }
}

impl<'a> WireRelay<'a> {
    /// Whether `relay` equals the canonical [`PacketRoute::Direct`] carrier for `tx_destination`.
    fn matches_direct_default(relay: &MessageRelay, tx_destination: Did) -> bool {
        relay.destination == tx_destination
            && relay.next_hop == tx_destination
            && relay.hop_budget == crate::message::HopBudget::MAX
            && relay.stage == crate::dht::delivery::RouteStage::TOWARD
            && relay.path.is_none()
    }

    /// Whether this wire view equals the canonical [`PacketRoute::Direct`] carrier.
    fn is_direct_default(&self) -> bool {
        self.redirected_destination.is_none()
            && self.intermediate_next_hop.is_none()
            && self.hop_budget == crate::message::HopBudget::MAX
            && self.stage == crate::dht::delivery::RouteStage::TOWARD
            && self.path.is_none()
    }

    /// Construct the canonical [`PacketRoute::Direct`] carrier for `tx_destination`.
    const fn direct_relay(tx_destination: Did) -> MessageRelay {
        MessageRelay {
            next_hop: tx_destination,
            destination: tx_destination,
            hop_budget: crate::message::HopBudget::MAX,
            stage: crate::dht::delivery::RouteStage::TOWARD,
            path: None,
        }
    }

    /// Borrow a compact wire view of `relay`, eliding `destination` and `next_hop` when redundant.
    fn view(relay: &'a MessageRelay, tx_destination: Did) -> Self {
        let redirected_destination =
            (relay.destination != tx_destination).then_some(relay.destination);
        let intermediate_next_hop = (relay.next_hop != relay.destination).then_some(relay.next_hop);
        Self {
            redirected_destination,
            intermediate_next_hop,
            hop_budget: relay.hop_budget,
            stage: relay.stage,
            path: relay.path.as_ref().map(Cow::Borrowed),
        }
    }

    /// Reconstruct a full [`MessageRelay`] from this compact wire view and `tx_destination`.
    fn into_relay(self, tx_destination: Did) -> MessageRelay {
        let destination = self.redirected_destination.unwrap_or(tx_destination);
        let next_hop = self.intermediate_next_hop.unwrap_or(destination);
        MessageRelay {
            next_hop,
            destination,
            hop_budget: self.hop_budget,
            stage: self.stage,
            path: self.path.map(Cow::into_owned),
        }
    }
}

impl<'a> WirePayload<'a> {
    /// View `payload` with `sessions` in its active slot(s). Nothing is copied: every field borrows.
    ///
    /// Pre: `sessions` matches `payload.delegations()` in shape, and each reference stands for the
    /// session in its slot (it is that session inline, or its digest); the round-trip law holds
    /// only then.
    pub(crate) fn view(
        payload: &'a MessagePayload,
        sessions: PacketSlots<DelegationRef<'a>>,
    ) -> Self {
        let transaction = &payload.transaction;
        let origin_route = |origin_session| {
            let route =
                if WireRelay::matches_direct_default(&payload.relay, transaction.destination) {
                    PacketRoute::Direct
                } else {
                    PacketRoute::OriginRouted(WireRelay::view(
                        &payload.relay,
                        transaction.destination,
                    ))
                };
            (origin_session, route)
        };
        let (origin_session, route) = match (&payload.forwarder, sessions) {
            (None, PacketSlots::OriginOnly(origin_session)) => origin_route(origin_session),
            (None, PacketSlots::Forwarded { origin, .. }) => origin_route(origin),
            (
                Some(ForwarderProof::Signature(forwarder)),
                PacketSlots::Forwarded {
                    origin: origin_session,
                    hop: hop_session,
                },
            ) => (origin_session, PacketRoute::Forwarded {
                relay: WireRelay::view(&payload.relay, transaction.destination),
                forwarder: WireForwarder::Signature(Box::new(WireVerification::view(
                    forwarder,
                    hop_session,
                ))),
            }),
            (Some(ForwarderProof::Signature(forwarder)), PacketSlots::OriginOnly(origin)) => {
                (origin, PacketRoute::Forwarded {
                    relay: WireRelay::view(&payload.relay, transaction.destination),
                    forwarder: WireForwarder::Signature(Box::new(WireVerification::view(
                        forwarder,
                        DelegationRef::inline(&forwarder.delegation),
                    ))),
                })
            }
            (Some(ForwarderProof::LinkMac(mac)), sessions) => (
                match sessions {
                    PacketSlots::OriginOnly(o) | PacketSlots::Forwarded { origin: o, .. } => o,
                },
                PacketRoute::Forwarded {
                    relay: WireRelay::view(&payload.relay, transaction.destination),
                    forwarder: WireForwarder::LinkMac {
                        ttl_ms: mac.ttl_ms(),
                        ts_ms: mac.ts_ms(),
                        tag: *mac.tag(),
                    },
                },
            ),
        };
        Self {
            transaction: WireTransaction {
                destination: transaction.destination,
                tx_id: transaction.tx_id,
                sequence: transaction.sequence,
                reply_via: transaction.reply_via,
                data: Cow::Borrowed(transaction.data.as_ref()),
                verification: WireVerification::view(&transaction.verification, origin_session),
            },
            route,
        }
    }

    /// View `payload` for transmission over a keyed link: `origin` uses `origin_session`, and any
    /// `forwarder` is projected onto a `16`-byte `HMAC-SHA256-128` [`WireForwarder::LinkMac`]
    /// computed with `keys` under `network_id`.
    pub(crate) fn view_with_link_mac(
        payload: &'a MessagePayload,
        origin_session: DelegationRef<'a>,
        network_id: u32,
        keys: &LinkSessionKeys,
    ) -> Self {
        let transaction = &payload.transaction;
        let route = match &payload.forwarder {
            None => {
                if WireRelay::matches_direct_default(&payload.relay, transaction.destination) {
                    PacketRoute::Direct
                } else {
                    PacketRoute::OriginRouted(WireRelay::view(
                        &payload.relay,
                        transaction.destination,
                    ))
                }
            }
            Some(forwarder) => {
                let ttl_ms = forwarder.ttl_ms();
                let ts_ms = forwarder.ts_ms();
                let tag = keys.sign_hop_mac(
                    network_id,
                    forwarder.hop_signer(),
                    ttl_ms,
                    ts_ms,
                    &transaction.signed_hash(),
                );
                PacketRoute::Forwarded {
                    relay: WireRelay::view(&payload.relay, transaction.destination),
                    forwarder: WireForwarder::LinkMac { ttl_ms, ts_ms, tag },
                }
            }
        };
        Self {
            transaction: WireTransaction {
                destination: transaction.destination,
                tx_id: transaction.tx_id,
                sequence: transaction.sequence,
                reply_via: transaction.reply_via,
                data: Cow::Borrowed(transaction.data.as_ref()),
                verification: WireVerification::view(&transaction.verification, origin_session),
            },
            route,
        }
    }

    /// View `payload` with `origin` inline and any `forwarder` projected to [`WireForwarder::LinkMac`].
    pub(crate) fn inline_with_link_mac(
        payload: &'a MessagePayload,
        network_id: u32,
        keys: &LinkSessionKeys,
    ) -> Self {
        Self::view_with_link_mac(
            payload,
            DelegationRef::inline(&payload.transaction.verification.delegation),
            network_id,
            keys,
        )
    }

    /// Sizing-only view with `origin` inline and any `forwarder` shaped as [`WireForwarder::LinkMac`]
    /// (since fixed-width `[u8; 16]` has constant serialized size regardless of `tag` contents).
    pub(crate) fn inline_keyed_link_sizing_view(payload: &'a MessagePayload) -> Self {
        let transaction = &payload.transaction;
        let route = match &payload.forwarder {
            None => {
                if WireRelay::matches_direct_default(&payload.relay, transaction.destination) {
                    PacketRoute::Direct
                } else {
                    PacketRoute::OriginRouted(WireRelay::view(
                        &payload.relay,
                        transaction.destination,
                    ))
                }
            }
            Some(forwarder) => PacketRoute::Forwarded {
                relay: WireRelay::view(&payload.relay, transaction.destination),
                forwarder: WireForwarder::LinkMac {
                    ttl_ms: forwarder.ttl_ms(),
                    ts_ms: forwarder.ts_ms(),
                    tag: [0_u8; LINK_HOP_MAC_BYTES],
                },
            },
        };
        Self {
            transaction: WireTransaction {
                destination: transaction.destination,
                tx_id: transaction.tx_id,
                sequence: transaction.sequence,
                reply_via: transaction.reply_via,
                data: Cow::Borrowed(transaction.data.as_ref()),
                verification: WireVerification::view(
                    &transaction.verification,
                    DelegationRef::inline(&transaction.verification.delegation),
                ),
            },
            route,
        }
    }

    /// View `payload` with every active session inline: the self-contained frame, valid on any link
    /// and in any context that has no link at all.
    pub(crate) fn inline(payload: &'a MessagePayload) -> Self {
        Self::view(payload, payload.delegations().map(DelegationRef::inline))
    }

    /// View `payload` with each active slot travelling as `encoding` says: the session inline, or
    /// its digest.
    #[cfg(test)]
    pub(crate) fn encoded(
        payload: &'a MessagePayload,
        encoding: PacketSlots<SlotEncoding>,
    ) -> Result<Self> {
        let slot = |(session, encoding): (&'a Delegation, SlotEncoding)| match encoding {
            SlotEncoding::Inline => Ok(DelegationRef::inline(session)),
            SlotEncoding::Referenced => session.digest().map(DelegationRef::Digest),
        };
        let sessions = match (payload.delegations(), encoding) {
            (PacketSlots::OriginOnly(origin), PacketSlots::OriginOnly(origin_enc))
            | (
                PacketSlots::OriginOnly(origin),
                PacketSlots::Forwarded {
                    origin: origin_enc, ..
                },
            ) => PacketSlots::OriginOnly(slot((origin, origin_enc))?),
            (
                PacketSlots::Forwarded { origin, hop },
                PacketSlots::Forwarded {
                    origin: origin_enc,
                    hop: hop_enc,
                },
            ) => PacketSlots::Forwarded {
                origin: slot((origin, origin_enc))?,
                hop: slot((hop, hop_enc))?,
            },
            (PacketSlots::Forwarded { origin, hop }, PacketSlots::OriginOnly(enc)) => {
                PacketSlots::Forwarded {
                    origin: slot((origin, enc))?,
                    hop: slot((hop, enc))?,
                }
            }
        };
        Ok(Self::view(payload, sessions))
    }

    /// Enforce canonical [`PacketRoute`] invariants on a decoded wire payload before slot
    /// resolution.
    fn validate_canonical(&self) -> Result<()> {
        match &self.route {
            PacketRoute::Direct => Ok(()),
            PacketRoute::OriginRouted(relay) if relay.is_direct_default() => {
                Err(Error::InvalidMessage(
                    "non-canonical OriginRouted frame matches Direct route".to_owned(),
                ))
            }
            PacketRoute::OriginRouted(_) => Ok(()),
            PacketRoute::Forwarded {
                forwarder: WireForwarder::Signature(forwarder),
                ..
            } if forwarder.delegation == self.transaction.verification.delegation => {
                Err(Error::InvalidMessage(
                    "non-canonical Forwarded frame repeats origin delegation".to_owned(),
                ))
            }
            PacketRoute::Forwarded { .. } => Ok(()),
        }
    }

    /// The payload, with every slot required inline: the self-contained reading, valid outside
    /// any link. A slot sent by reference is refused as
    /// [`Error::DelegationReferenceUnresolved`], and a link-MAC hop proof is refused outside a
    /// bound link.
    pub(crate) fn into_self_contained(self) -> Result<MessagePayload> {
        if matches!(self.route, PacketRoute::Forwarded {
            forwarder: WireForwarder::LinkMac { .. },
            ..
        }) {
            return Err(Error::InvalidMessage(
                "link-MAC forwarder proof outside bound link".to_owned(),
            ));
        }
        let payload = self.resolve_on_link(Did::default(), resolve_inline)?;
        Self::ensure_distinct_forwarder(&payload)?;
        Ok(payload)
    }

    /// Resolve a reassembled inline frame arriving on the bound link with `link_peer`, allowing
    /// [`WireForwarder::LinkMac`] attributed to `link_peer`.
    pub(crate) fn into_inline_on_link(self, link_peer: Did) -> Result<MessagePayload> {
        let payload = self.resolve_on_link(link_peer, resolve_inline)?;
        Self::ensure_distinct_forwarder(&payload)?;
        Ok(payload)
    }

    /// Ensure a resolved `forwarder` does not repeat the origin delegation or self-relay.
    fn ensure_distinct_forwarder(payload: &MessagePayload) -> Result<()> {
        match &payload.forwarder {
            Some(ForwarderProof::Signature(f))
                if f.delegation == payload.transaction.verification.delegation =>
            {
                Err(Error::InvalidMessage(
                    "non-canonical Forwarded frame repeats origin delegation".to_owned(),
                ))
            }
            Some(ForwarderProof::LinkMac(mac)) if mac.hop_did() == payload.transaction.origin() => {
                Err(Error::InvalidMessage(
                    "non-canonical Forwarded frame repeats origin DID in LinkMac".to_owned(),
                ))
            }
            _ => Ok(()),
        }
    }

    /// Whether this payload's transaction belongs to a public, cleartext-signed traffic class
    /// eligible for outer wire-frame compression (`MessageCategory::DhtControl` or
    /// `MessageCategory::Storage`).
    ///
    /// Law (compression boundary, #1280): `MessageCategory::Application` (including E2E and
    /// fixed-width Onion frames) never compresses on the wire and is rejected if received as
    /// [`FrameKind::CompressedPayload`].
    pub(crate) fn permits_wire_compression(&self) -> bool {
        MessageKind::from_wire(self.transaction.data.as_ref()).is_ok_and(|kind| {
            matches!(
                kind.class(),
                MessageCategory::DhtControl | MessageCategory::Storage
            )
        })
    }

    /// The frame bytes: the frame header of a payload (`frame`), then the encoded body.
    ///
    /// When the carried transaction is `MessageCategory::DhtControl` or
    /// `MessageCategory::Storage` and the serialized body fits
    /// [`MAX_COMPRESSED_PAYLOAD_BYTES`], the body is compressed with
    /// `lz4_flex::block::compress` and emitted as [`FrameKind::CompressedPayload`] iff the
    /// compressed representation is strictly smaller than the uncompressed body; otherwise it
    /// travels uncompressed as [`FrameKind::Payload`].
    pub(crate) fn to_wire(&self) -> Result<Bytes> {
        let body = rings_codec::serialize(self).map_err(Error::CodecSerialize)?;
        if body.len() <= MAX_COMPRESSED_PAYLOAD_BYTES && self.permits_wire_compression() {
            let compressed = lz4_flex::block::compress_with_dict(&body, WIRE_COMPRESSION_DICT);
            if compressed.len() < body.len() {
                return frame_bytes(FrameKind::CompressedPayload, &compressed);
            }
        }
        frame_bytes(FrameKind::Payload, body.as_slice())
    }

    /// The uncompressed length of [`Self::to_wire`], without allocating it.
    pub(crate) fn wire_size(&self) -> Result<usize> {
        let bytes = rings_codec::serialized_size(self).map_err(Error::CodecSerialize)?;
        let body = usize::try_from(bytes).map_err(|_| Error::MessageSizeOverflow)?;
        FRAME_HEADER_LEN
            .checked_add(body)
            .ok_or(Error::MessageSizeOverflow)
    }

    /// What each active delegation slot holds.
    pub(crate) const fn delegation_refs(&self) -> PacketSlots<&DelegationRef<'a>> {
        let origin = &self.transaction.verification.delegation;
        match &self.route {
            PacketRoute::Direct
            | PacketRoute::OriginRouted(_)
            | PacketRoute::Forwarded {
                forwarder: WireForwarder::LinkMac { .. },
                ..
            } => PacketSlots::OriginOnly(origin),
            PacketRoute::Forwarded {
                forwarder: WireForwarder::Signature(forwarder),
                ..
            } => PacketSlots::Forwarded {
                origin,
                hop: &forwarder.delegation,
            },
        }
    }

    /// The encoded message, readable before the slots are resolved.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn transaction_data(&self) -> &[u8] {
        self.transaction.data.as_ref()
    }

    /// The transaction id, readable before the slots are resolved.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) const fn transaction_id(&self) -> uuid::Uuid {
        self.transaction.tx_id
    }

    /// Resolve active delegation slot(s) on the link from `link_peer`, origin first.
    ///
    /// Owned fields move; nothing is copied for a decoded frame.
    pub(crate) fn resolve_on_link<E>(
        self,
        link_peer: Did,
        mut resolve: impl FnMut(DelegationRef<'a>) -> std::result::Result<Delegation, E>,
    ) -> std::result::Result<MessagePayload, E> {
        let Self { transaction, route } = self;
        let origin = transaction.verification.resolve(&mut resolve)?;
        let tx_destination = transaction.destination;
        let (relay, forwarder) = match route {
            PacketRoute::Direct => (WireRelay::direct_relay(tx_destination), None),
            PacketRoute::OriginRouted(relay) => (relay.into_relay(tx_destination), None),
            PacketRoute::Forwarded {
                relay,
                forwarder: WireForwarder::Signature(forwarder),
            } => (
                relay.into_relay(tx_destination),
                Some(ForwarderProof::Signature(forwarder.resolve(&mut resolve)?)),
            ),
            PacketRoute::Forwarded {
                relay,
                forwarder: WireForwarder::LinkMac { ttl_ms, ts_ms, tag },
            } => (
                relay.into_relay(tx_destination),
                Some(ForwarderProof::LinkMac(LinkMacProof::unauthenticated(
                    link_peer, ttl_ms, ts_ms, tag,
                ))),
            ),
        };
        Ok(MessagePayload {
            transaction: Transaction {
                destination: tx_destination,
                tx_id: transaction.tx_id,
                sequence: transaction.sequence,
                reply_via: transaction.reply_via,
                data: Bytes::from(transaction.data.into_owned()),
                verification: origin,
            },
            relay,
            forwarder,
        })
    }

    /// Test-convenience slot resolver when no `LinkMac` peer attribution is needed.
    #[cfg(test)]
    pub(crate) fn resolve<E>(
        self,
        resolve: impl FnMut(DelegationRef<'a>) -> std::result::Result<Delegation, E>,
    ) -> std::result::Result<MessagePayload, E> {
        self.resolve_on_link(Did::default(), resolve)
    }
}

/// Unsigned link-local control signals exchanged over an authenticated transport edge:
/// delegation reference leases (`Known` / `Unknown`) and neighbor liveness challenges
/// (`Ping` / `Pong`, #1370).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) enum LinkControl {
    /// "A frame of yours carried this session inline and it verified: you may reference it for
    /// `remaining_ms` more." A duration, so that no clock is compared with another; see the
    /// lease law of `swarm::session_link`.
    Known {
        /// The session leased.
        digest: DelegationDigest,
        /// What is left of the lease in milliseconds when the end that sent this frame granted or
        /// renewed it.
        remaining_ms: u64,
    },
    /// "A frame of yours referenced this digest and I do not hold it: the frame was dropped;
    /// send the session inline."
    Unknown(DelegationDigest),
    /// Unsigned link-local liveness challenge (`nonce`) carried on `ChannelLane::PRIORITY`.
    Ping(u64),
    /// Unsigned link-local liveness answer echoing `Ping(nonce)` on `ChannelLane::PRIORITY`.
    Pong(u64),
}

impl LinkControl {
    /// The session this frame is about, if it is a delegation lease control frame.
    pub(crate) const fn session_digest(&self) -> Option<DelegationDigest> {
        match self {
            Self::Known { digest, .. } | Self::Unknown(digest) => Some(*digest),
            Self::Ping(_) | Self::Pong(_) => None,
        }
    }

    /// Deterministic transfer correlation identity shared by a liveness `Ping(nonce)` and its
    /// echoing `Pong(nonce)` (`None` for delegation-lease `Known`/`Unknown` frames), tagged in
    /// the upper 64 bits (`1 << 64`) to avoid RFC 4122 v4 UUID collisions.
    pub(crate) const fn liveness_correlation_id(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Ping(nonce) | Self::Pong(nonce) => {
                Some(uuid::Uuid::from_u128((1_u128 << 64) | (*nonce as u128)))
            }
            Self::Known { .. } | Self::Unknown(_) => None,
        }
    }

    /// The frame bytes: the frame header of a link-control frame (`frame`), then the encoded
    /// body.
    pub(crate) fn to_wire(&self) -> Result<Bytes> {
        let body = rings_codec::serialize(self).map_err(Error::CodecSerialize)?;
        frame_bytes(FrameKind::LinkControl, body.as_slice())
    }
}

/// One decoded frame.
pub(crate) enum LinkFrame {
    /// A payload whose delegation slots may still be references.
    Payload(Box<WirePayload<'static>>),
    /// A link-control frame.
    Control(LinkControl),
    /// A sub-signature fragment of a chunked payload frame.
    Fragment(crate::chunk::Chunk),
}

impl LinkFrame {
    /// Decode one frame by its header (the frame-header law of `frame`).
    ///
    /// ```text
    ///   bytes ─┬─ header of this version, payload ────────────▶ Payload(decode body)
    ///          ├─ header of this version, compressed payload ─▶ Payload(decompress & decode body)
    ///          ├─ header of this version, link control ───────▶ Control(decode body)
    ///          ├─ header of another version ──────────────────▶ IncompatibleWireVersion
    ///          └─ otherwise ──────────────────────────────────▶ UnmarkedFrame
    /// ```
    #[cfg(test)]
    pub(crate) fn from_wire(bytes: &[u8]) -> Result<Self> {
        Self::from_wire_with_uncompressed_len(bytes).map(|(frame, _)| frame)
    }

    /// Decode one frame and report its uncompressed wire length (`FRAME_HEADER_LEN` plus the
    /// uncompressed body length), so inbound capacity and reassembly budgets account for the
    /// decompressed representation (#1280).
    pub(crate) fn from_wire_with_uncompressed_len(bytes: &[u8]) -> Result<(Self, usize)> {
        Self::from_wire_with_max_uncompressed_len(bytes, MAX_COMPRESSED_FRAME_WIRE_BYTES)
    }

    /// Decode one frame while bounding any LZ4 decompression buffer to `max_uncompressed_wire_bytes`.
    pub(crate) fn from_wire_with_max_uncompressed_len(
        bytes: &[u8],
        max_uncompressed_wire_bytes: usize,
    ) -> Result<(Self, usize)> {
        let (kind, body) = split_frame(bytes)?;
        match kind {
            FrameKind::Payload => {
                let payload: Box<WirePayload<'static>> = rings_codec::deserialize(body)
                    .map(Box::new)
                    .map_err(Error::CodecDeserialize)?;
                payload.validate_canonical()?;
                Ok((Self::Payload(payload), bytes.len()))
            }
            FrameKind::CompressedPayload => {
                let max_payload_bytes = max_uncompressed_wire_bytes
                    .saturating_sub(FRAME_HEADER_LEN)
                    .min(MAX_COMPRESSED_PAYLOAD_BYTES);
                let (payload, uncompressed_len) =
                    decompress_compressed_payload_frame(body, max_payload_bytes)?;
                Ok((Self::Payload(payload), uncompressed_len))
            }
            FrameKind::LinkControl => rings_codec::deserialize(body)
                .map(|control| (Self::Control(control), bytes.len()))
                .map_err(Error::CodecDeserialize),
            FrameKind::Fragment => rings_codec::deserialize(body)
                .map(|chunk| (Self::Fragment(chunk), bytes.len()))
                .map_err(Error::CodecDeserialize),
            FrameKind::Encrypted => Err(Error::InvalidMessage(
                "encrypted link frame must be opened with LinkSessionKeys before decoding"
                    .to_owned(),
            )),
        }
    }
}

/// Decompress and canonically validate a [`FrameKind::CompressedPayload`] body using a reusable
/// thread-local scratch buffer so malformed compressed frames never trigger per-packet 64 KiB
/// heap allocations and zero-fills (#1441).
fn decompress_compressed_payload_frame(
    body: &[u8],
    max_payload_bytes: usize,
) -> Result<(Box<WirePayload<'static>>, usize)> {
    if body.is_empty() || body.len() >= max_payload_bytes {
        return Err(Error::InvalidMessage(
            "compressed payload frame body length is out of bounds".to_owned(),
        ));
    }
    std::thread_local! {
        static LZ4_SCRATCH: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    LZ4_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        if scratch.len() < max_payload_bytes {
            scratch.resize(max_payload_bytes, 0);
        }
        let dst = scratch
            .get_mut(..max_payload_bytes)
            .ok_or(Error::MessageSizeOverflow)?;
        let written = lz4_flex::block::decompress_into_with_dict(body, dst, WIRE_COMPRESSION_DICT)
            .map_err(|error| {
                Error::InvalidMessage(format!(
                    "compressed payload frame failed LZ4 decompression: {error}"
                ))
            })?;
        // Reject non-shrinking compressed frames so compression cannot amplify wire budgets.
        if body.len() >= written {
            return Err(Error::InvalidMessage(
                "compressed payload frame did not shrink body".to_owned(),
            ));
        }
        let decompressed = scratch.get(..written).ok_or(Error::MessageSizeOverflow)?;
        let uncompressed_len = FRAME_HEADER_LEN
            .checked_add(written)
            .ok_or(Error::MessageSizeOverflow)?;
        let payload: Box<WirePayload<'static>> = rings_codec::deserialize(decompressed)
            .map(Box::new)
            .map_err(Error::CodecDeserialize)?;
        payload.validate_canonical()?;
        if !payload.permits_wire_compression() {
            return Err(Error::InvalidMessage(
                "compressed payload frame carries a message category that forbids compression"
                    .to_owned(),
            ));
        }
        Ok((payload, uncompressed_len))
    })
}

/// Resolve a slot of a frame that travels outside any link: only an inline session resolves.
fn resolve_inline(delegation: DelegationRef<'_>) -> Result<Delegation> {
    match delegation {
        DelegationRef::Inline(session) => Ok(session.into_owned()),
        DelegationRef::Digest(digest) => Err(Error::DelegationReferenceUnresolved(digest)),
    }
}

#[cfg(test)]
#[test]
fn test_only_a_referenced_slot_carries_an_established_authorization() {
    assert_eq!(
        SlotEncoding::Inline.delegator_authorization(),
        DelegatorAuthorization::Verify
    );
    assert_eq!(
        SlotEncoding::Referenced.delegator_authorization(),
        DelegatorAuthorization::Established
    );
}
