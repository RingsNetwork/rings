//! Constant variables.

use std::num::NonZeroU32;

pub use rings_transport::core::transport::MIN_MAX_MESSAGE_SIZE;

/// Default time-to-live in milliseconds, shared by message signatures and DHT entries.
///
/// A message proof is live for this long after its timestamp; a DHT entry stamped at the
/// operation boundary is retained for this long after it was issued.
pub const DEFAULT_TTL_MS: u64 = 600 * 1000;
/// Maximum accepted time-to-live in milliseconds for message signatures and DHT entries.
pub const MAX_TTL_MS: u64 = DEFAULT_TTL_MS * 10;
/// Default retention in milliseconds of a relay inbox, the messages held for an offline peer.
///
/// A peer that returns within this window after the last message held for it still receives the
/// whole inbox. The policy is safe only because every inbox element carries a witness the
/// storage owner verifies itself (see `dht::entry::inbox`).
pub const DEFAULT_RELAY_INBOX_TTL_MS: u64 = 24 * 3600 * 1000;
/// Maximum accepted retention in milliseconds of a relay inbox.
pub const MAX_RELAY_INBOX_TTL_MS: u64 = DEFAULT_RELAY_INBOX_TTL_MS * 7;
/// Accepted timestamp drift in milliseconds.
pub const TS_OFFSET_TOLERANCE_MS: u128 = 3000;
/// The forwards a fresh relay carrier holds, and the most any carrier can hold.
///
/// A greedy Chord route over `N` nodes with a finger table spanning the identifier space takes
/// about `log2 N` finger hops, so this covers overlays far wider than any the relay routes over.
/// A ring whose finger table does not span the space (the small tables of simulated networks)
/// routes by successor walk instead, whose length is the ring size and is known to no node, so
/// the budget is a network constant rather than a per-ring derivation; it covers such rings up
/// to 65 nodes. Delivery toward a node never cycles (see `dht::delivery`): a route takes at most
/// `2|V|` hops, so the budget ends one only when such a correct route is longer than it.
pub const MAX_RELAY_HOPS: u8 = 64;
/// Maximum number of fetched entries the local DHT cache retains before evicting the
/// least recently written one.
pub const LOCAL_CACHE_CAPACITY: NonZeroU32 = match NonZeroU32::new(1024) {
    Some(capacity) => capacity,
    None => unreachable!(),
};
/// Default session time-to-live in milliseconds.
pub const DEFAULT_DELEGATION_TTL_MS: u64 = 30 * 24 * 3600 * 1000;
/// Ceiling on one logical message, 60 MB. The transport channel frame size is not
/// derived from it: the transport negotiates `max_message_size` per connection
/// and the chunk layer sizes frames to that.
pub const TRANSPORT_MAX_SIZE: usize = 60_000_000;
/// Bytes reserved, per chunk, for the [`rings_transport::core::frame::FrameKind::Fragment`] link
/// frame header and Postcard `Chunk` metadata around each fragment's payload slice (#1368).
/// The chunk *data* size is the connection's negotiated `max_message_size` minus this reserve,
/// so the wrapped on-wire message stays within the channel limit.
///
/// Derivation: the encoded size, less its chunk data, of the widest [`crate::chunk::Chunk`] frame
/// emitted by [`crate::chunk::Chunk::to_wire`]: the 9-byte `LinkFrame` header (`"RINGS\0"` +
/// `WIRE_VERSION` + `FrameKind::Fragment`), the `[position, total]` `[u32; 2]` header at the most
/// chunks one message is cut into (`TRANSPORT_MAX_SIZE.div_ceil(MIN_CHUNK_DATA) = 58_594`, 3-byte
/// Postcard varint each = 6), the varint length prefix of `MAX_CHANNEL_MESSAGE_SIZE` data bytes
/// (3), the length-prefixed 16-byte `uuid::Uuid` (`1 + 16 = 17`), and `ts_ms` + `ttl_ms` at
/// `u64::MAX` (10 bytes each = 20): `9 + 6 + 3 + 17 + 20 = 55`, witnessed with equality by
/// `test_chunk_envelope_reserves_are_the_widest_framed_chunk`.
pub const MAX_CHUNK_ENVELOPE_OVERHEAD: usize = 55;
/// Bytes a whole `MessagePayload` `LinkFrame` encodes beyond its message's own encoding, at most:
/// the envelope reserve of a payload sent unchunked, such as a storage hand-off batch.
///
/// Derivation: every envelope field at its widest, two distinct delegation slots (`origin != hop`)
/// each with the widest delegation, `reply_via`, `relay.destination != transaction.destination`,
/// `relay.next_hop != relay.destination`, and the relay aim present (a relayed payload may carry
/// all of them), the widest signaling path an honest carrier records (connect signaling, #947: a
/// return retracing a full hop budget of relays, which `Law (Bound)` of the path caps, each hop
/// its DID's 20 canonical bytes, #952), and the length prefix of a message of up to
/// `MAX_CHANNEL_MESSAGE_SIZE` bytes; the supremum, witnessed with equality by
/// `test_payload_envelope_reserve_is_the_widest_envelope`.
pub const MAX_PAYLOAD_ENVELOPE_OVERHEAD: usize = 25067;
/// Bytes a whole `MessagePayload` `LinkFrame` encodes beyond its message's own encoding on a keyed
/// link (`#1402`, `#1410`), at most: one inline `SLH-DSA-SHA2-128s` origin delegation (`1,345`-byte
/// `Secp256k1MlDsa44PublicKey` + `32`-byte KEM commitment digest included), its `2,485`-byte
/// `Secp256k1MlDsa44` origin signature, plus a `37`-byte `WireForwarder::LinkMac`, witnessed with
/// equality by `test_payload_envelope_reserve_is_the_widest_envelope`.
pub const MAX_KEYED_LINK_PAYLOAD_ENVELOPE_OVERHEAD: usize = 13285;
/// Maximum bytes of one binary handshake step payload (`ConnectNode.handshake`), enforced at
/// creation, deserialization, and handshake admission (#1130, #1291, #1410).
///
/// Bounds the widest DHT control message below [`MIN_MAX_MESSAGE_SIZE`] (`< 16 KiB`) regardless of
/// the concrete transport backend's handshake format.
pub const MAX_HANDSHAKE_BYTES: usize = 1800;
/// Encoded bytes of a `Message::Connect`, at most (#1130, #1291, #1372, #1402, #1410): the
/// `Message` variant tag (1), `ConnectStep::InitialOffer` (1), the varint length prefix of
/// [`MAX_HANDSHAKE_BYTES`] (2), [`MAX_HANDSHAKE_BYTES`] (1800), `DhtProtocolMode` at its widest
/// (`u32::MAX` network ID, 5; two `u16::MAX` counts, 3 each), `RelayCustody` (1), and
/// `ConnectLinkKem::Offer` (`1 + 1219 = 1220`), `1 + 1 + 2 + 1800 + 5 + 3 + 3 + 1 + 1220 = 3036`;
/// witnessed with equality by `test_min_max_message_size_fits_widest_control_payloads_whole`.
pub const CONNECT_NODE_WIRE_MAX: usize = MAX_HANDSHAKE_BYTES + 1236;
/// Control-frame law (#1130, #1367, #1372, #1401, #1402, #1410): the transport's
/// [`MIN_MAX_MESSAGE_SIZE`] floor equals the widest keyed-link `Message::Connect` frame
/// (`CONNECT_NODE_WIRE_MAX` plus the `13284`-byte `< 16 KiB` keyed-link `WirePayload` envelope plus
/// the `26`-byte [`crate::swarm::link_crypto::LINK_AEAD_OVERHEAD`], `3036 + 13284 + 26 = 16346 <
/// 16384`), so `WireReserves::PRODUCTION.plan` keeps every DHT control frame `Framing::Whole` even
/// on `16 KiB` browser WebRTC data channels.
const _: () = assert!(
    MIN_MAX_MESSAGE_SIZE
        == CONNECT_NODE_WIRE_MAX
            + (MAX_KEYED_LINK_PAYLOAD_ENVELOPE_OVERHEAD - 1)
            + crate::swarm::link_crypto::LINK_AEAD_OVERHEAD
        && MIN_MAX_MESSAGE_SIZE < 16_384,
    "MIN_MAX_MESSAGE_SIZE must match the widest keyed-link Message::Connect frame and stay below 16 KiB"
);
/// Smallest per-chunk *data* payload we are willing to produce. A peer that advertises a
/// `max_message_size` so small that, after the envelope reserves, fewer than this many data bytes
/// fit per chunk is rejected outright (`WireReserves::plan` returns `None`) rather than fragmenting a
/// message into a huge number of near-empty chunks. This bounds the chunk count for any payload:
/// at most `TRANSPORT_MAX_SIZE / MIN_CHUNK_DATA` chunks.
pub const MIN_CHUNK_DATA: usize = 1024;
/// Maximum number of encoded payloads kept in a data topic.
pub const ENTRY_DATA_MAX_LEN: usize = 1024;
/// Maximum number of secondary co-author add dots a data carrier may hold across all elements
/// without truncating live attributions (`4 * ENTRY_DATA_MAX_LEN`).
///
/// Enforced by refusal (`Error::EntryElementsExceedMax`) rather than per-element truncation so
/// carrier join commutes and associates across concurrent co-authors and per-actor tombstones.
pub const ENTRY_CO_DOTS_MAX_LEN: usize = ENTRY_DATA_MAX_LEN * 4;
/// Maximum number of secondary per-actor reset floors a data carrier may carry alongside
/// `register`.
pub const ENTRY_CO_REGISTERS_MAX_LEN: usize = ENTRY_DATA_MAX_LEN;
/// Ceiling applied to foreign-actor HLC counters observed from cache, replicated storage, or
/// inbound operations during local stamping (`2^30 - 1`), leaving over `3.22e9` strictly
/// admissible local HLC steps below [`MAX_ADMITTED_HLC_COUNTER`].
pub const HLC_EXTERNAL_COUNTER_CAP: u32 = u32::MAX / 4;
/// Maximum HLC logical counter admitted on [`crate::dht::entry::EntryVersion`]s and
/// [`crate::dht::entry::SignedDataMutation`] claims (`u32::MAX - 3`, matching the exact ceiling of
/// `EntryVersion::after` immediately below the reserved wire sentinels `u32::MAX - 2 ..= u32::MAX`).
pub const MAX_ADMITTED_HLC_COUNTER: u32 = u32::MAX - 3;
/// Maximum Merkle inclusion proof depth (`ceil(log2(ENTRY_DATA_MAX_LEN)) = 10`) for a batch
/// mutation over at most [`ENTRY_DATA_MAX_LEN`] leaves.
pub const MAX_MERKLE_PROOF_DEPTH: usize = 10;
/// Maximum serialized byte length of a packed [`crate::dht::entry::SignedDataMutation`] proof
/// bundle inside `WireEntryCrdt` (`22 MiB`, leaving over `3 MiB` of envelope headroom alongside
/// `DATA_CARRIER_WIRE_MAX` below `TRANSPORT_MAX_SIZE = 60 MB`, #1401, #1410).
///
/// `WireProofBundle` interns distinct [`crate::delegation::Delegation`]s across batches so
/// [`ENTRY_PROOF_MAX_LEN`] batches sharing session delegations stay compact, while
/// `Entry::check_tombstone_bound` enforces this ceiling by refusal (`Error::EntryElementsExceedMax`)
/// before storage mutation so `WireEntryCrdt` never silently drops actor proofs and
/// `DATA_CARRIER_WIRE_MAX` plus packed proof dots stays strictly below [`TRANSPORT_MAX_SIZE`].
pub const MAX_PROOF_BUNDLE_BYTES: usize = 22 * 1024 * 1024;
/// Maximum number of held messages kept in a relay inbox.
pub const RELAY_INBOX_MAX_LEN: usize = 64;
/// The relay holds a writer keeps unacknowledged at once: one inbox's worth. A writer keeps
/// every hold it sends until a holder acknowledges it or its sender proof expires, and refuses
/// a hold beyond this bound to its local sender (`Error::RelayHoldsUnacknowledgedFull`) rather
/// than forget an earlier one.
pub const UNACKNOWLEDGED_RELAY_HOLDS_MAX: usize = RELAY_INBOX_MAX_LEN;
/// The default number of members a relay carrier is replicated to (#777, durable-records
/// Section X): the first `r` nodes that hold relay mail from the carrier's key owner on. A held
/// element is lost only if every one of them is lost within one repair delay; `r = 8` is aimed
/// at a loss below `10⁻³` over the 24 h retention with 90 % browser members (durable-records,
/// departure classes).
pub const DEFAULT_RELAY_INBOX_REPLICAS: usize = 8;
/// The default time a node is online before it declares that it holds relay mail (#777,
/// durable-records `Law (Age gate)`): until then it routes and fetches its own mail, but takes
/// no relay copy, so members are the nodes that stay.
pub const DEFAULT_RELAY_AGE_GATE_MS: u64 = 2 * 60 * 1000;
/// Maximum bytes of one element in a DHT storage entry.
///
/// The bound is per element so that filtering by it is a lattice morphism; with
/// [`ENTRY_DATA_MAX_LEN`] and [`DATA_TOMBSTONE_MAX_LEN`] it bounds every data carrier at
/// [`DATA_CARRIER_WIRE_MAX`] encoded bytes.
pub const ENTRY_PAYLOAD_MAX_BYTES: usize = 32 * 1024;
/// The most unstable removes one data carrier holds, `T_max` (#921; removal-stability paper,
/// Def. 6): its element cap, so a lookup reply's removes are no larger than its elements' count.
///
/// Law: a delta carrying more removes is inadmissible, and a join or an operation whose result
/// would hold more is refused, changing nothing; a data carrier's removes are never truncated,
/// since dropping an unstable remove resurrects the adds it covers. It admits `T_max / (H + σ)`,
/// about 10 removes a minute per topic, sustained; an application that needs more shards the
/// topic.
pub const DATA_TOMBSTONE_MAX_LEN: usize = ENTRY_DATA_MAX_LEN;
/// Maximum number of unique [`crate::dht::entry::SignedDataMutation`] items a data carrier may
/// hold (`register` + `co_registers` + `dots` + `co_dots` + `tombstones`).
pub const ENTRY_PROOF_MAX_LEN: usize = 1
    + ENTRY_CO_REGISTERS_MAX_LEN
    + ENTRY_DATA_MAX_LEN
    + ENTRY_CO_DOTS_MAX_LEN
    + DATA_TOMBSTONE_MAX_LEN;
/// The unstable removes an owner's removal store holds in all at the default successor capacity,
/// `B(3) = 328·128 + 16 384 + 7 168 + 16 384` (#920, #907; load-bounds paper, Sec. V), at most
/// about 19.6 MB stored ([`REMOVAL_STORED_ITEM_WIRE_MAX`] each): each connection slot's floor of
/// 128, a pool shared in fair claims, this node's own share, and the custody share of an
/// ownership hand-off. A ring with `s` successors holds `256(s − 3)` more, and its removal
/// store must be sized for them.
pub const REMOVAL_STORE_MAX_REMOVES: usize = crate::dht::REMOVAL_SHARES.bound(
    crate::dht::topology::edge_slots(crate::dht::topology::DEFAULT_SUCCESSOR_CAPACITY),
);
/// Encoded bytes a key-value store files per unstable item of the removal store, at most: the
/// pair of a storage key (a DID string, 43) and a record that holds that one item (its DID, 20;
/// an absent register, 1; the removes' length prefix, 1; one remove, [`ENTRY_TOMBSTONE_WIRE_MAX`];
/// and its charge, a principal's tag and a slot varint, 4). A record of one remove is the widest
/// per item: a register alone is narrower, and further removes share the key and the DID.
/// So a removal store holds [`REMOVAL_STORE_MAX_REMOVES`] items in at most
/// `REMOVAL_STORE_MAX_REMOVES · REMOVAL_STORED_ITEM_WIRE_MAX` bytes, about 13.9 MB; witnessed
/// with equality by `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const REMOVAL_STORED_ITEM_WIRE_MAX: usize = 43 + 20 + 1 + 1 + ENTRY_TOMBSTONE_WIRE_MAX + 4;
/// Maximum packed `PROOF_BUNDLE_DIGEST` chunks admitted across the removal store at the default
/// successor capacity (`REMOVAL_PROOF_CHUNK_SHARES`, #1429).
pub const REMOVAL_STORE_MAX_PROOF_CHUNKS: usize = crate::dht::REMOVAL_PROOF_CHUNK_SHARES.bound(
    crate::dht::topology::edge_slots(crate::dht::topology::DEFAULT_SUCCESSOR_CAPACITY),
);
/// Maximum serialized byte size of one packed `PROOF_BUNDLE_DIGEST` chunk (`ChargedRemove`, #1429).
pub const REMOVAL_PROOF_CHUNK_WIRE_MAX: usize = ENTRY_TOMBSTONE_WIRE_MAX + 4;
/// Encoded bytes of one element's length prefix, at most: the varint of
/// [`ENTRY_PAYLOAD_MAX_BYTES`].
///
/// Derivation: `32 768 < 2^21`, three 7-bit groups; witnessed with equality by
/// `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const ENTRY_ELEMENT_PREFIX_WIRE_MAX: usize = 3;
/// Encoded bytes of one element dot, at most.
///
/// Derivation: a version (a varint `u128` time, 19 bytes at its maximum; a varint `u32` counter,
/// 5 bytes; two DIDs encoded as 20 canonical bytes each) and a varint `u32` index (5 bytes),
/// `19 + 5 + 20 + 20 + 5 = 69`; witnessed with equality by
/// `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const ENTRY_DOT_WIRE_MAX: usize = 69;
/// Encoded bytes of one remove, at most: its 32-byte digest and its dot, `32 + 69 = 101`;
/// witnessed with equality by `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const ENTRY_TOMBSTONE_WIRE_MAX: usize = 32 + ENTRY_DOT_WIRE_MAX;
/// Encoded bytes of a carrier's register, at most: the option tag and a version,
/// `1 + 19 + 5 + 20 + 20 = 65`; witnessed with equality by
/// `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const ENTRY_REGISTER_WIRE_MAX: usize = 65;
/// Encoded bytes of a full data carrier's fixed fields, at most: its DID (20), the length
/// prefixes of its elements, dots, and removes (2 each at 1024), its kind (1), and its retention
/// bound (an option tag and a varint `u128`, 20), `20 + 2 + 1 + 2 + 2 + 20 = 47`; witnessed with
/// equality by `test_carrier_wire_suprema_are_the_widest_encodings`.
pub const ENTRY_CARRIER_HEADER_WIRE_MAX: usize = 47;
/// Encoded bytes of a data carrier, at most (#921; removal-stability paper, Prop. 4): every
/// element at [`ENTRY_PAYLOAD_MAX_BYTES`] with its prefix and dot, [`DATA_TOMBSTONE_MAX_LEN`]
/// removes and a register, `W = w_0 + D_max (P_max + λ + w_D) + T_max w_T + w_ρ`, about 33.83 MB.
///
/// Witnessed with equality by `test_carrier_wire_suprema_are_the_widest_encodings`, which
/// encodes a carrier at every bound.
pub const DATA_CARRIER_WIRE_MAX: usize = ENTRY_CARRIER_HEADER_WIRE_MAX
    + ENTRY_DATA_MAX_LEN
        * (ENTRY_PAYLOAD_MAX_BYTES + ENTRY_ELEMENT_PREFIX_WIRE_MAX + ENTRY_DOT_WIRE_MAX)
    + DATA_TOMBSTONE_MAX_LEN * ENTRY_TOMBSTONE_WIRE_MAX
    + ENTRY_REGISTER_WIRE_MAX;
/// Carrier law: a full carrier, removes included, must still be one transport message, since a
/// hand-off, a republish, and a lookup answer each carry a whole carrier. A quarter of
/// [`TRANSPORT_MAX_SIZE`] is reserved for the message and envelope around it.
const _: () = assert!(
    DATA_CARRIER_WIRE_MAX <= TRANSPORT_MAX_SIZE / 4 * 3,
    "a full carrier must fit one transport message with room for its envelope"
);
