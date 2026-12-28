//! Rings: Chord-based P2P overlay over WebRTC (`WIRE_VERSION = 8`).
//! --------------
//! - [Chord](crate::dht::PeerRing) is a structured p2p network based on the Chord protocol and 160-bit DIDs.
//! - [ElGamal](crate::ecc::elgamal) provides public-key group & AEAD encryption primitives over prime-order curves.
//! - [Swarm](crate::swarm) manages peer connections, routing, storage replication, and application message delivery.
//! - [Connection](rings_transport::core::transport::ConnectionInterface) provides multi-step connection handshaking across browser (WASM) and native runtimes.

//! # Connection
//!
//! There are three phases when node A connects to node B. So-called join a DHT Ring.
//!
//! 1. Handshake
//! - Node A creates a signed connection offer for node B via [`Swarm::create_offer`](crate::swarm::Swarm::create_offer)
//!   (or [`Swarm::offer_connection`](crate::swarm::Swarm::offer_connection) to retain the generation token) and sends it to node B.
//! - Node B processes the offer with [`Swarm::answer_offer`](crate::swarm::Swarm::answer_offer), returning an
//!   [`OfferReply`](crate::swarm::OfferReply) (`OfferReply::Answer` carrying the signed answer payload, or
//!   `OfferReply::CounterOffer` when a crossing offer prevails).
//! - Node A completes the handshake with [`Swarm::accept_answer`](crate::swarm::Swarm::accept_answer)
//!   (or [`Swarm::accept_answer_for`](crate::swarm::Swarm::accept_answer_for)) and awaits datachannel establishment.
//! 2. Join Ring
//! - After the connection creation, node A will ask node B for a successor.
//!   (A successor is the closest node on the Ring for node A.)
//!   If node B know another node X could be the successor of node A, it will respond with the `Did` of node X.
//! 3. Application messaging
//! - Once connected to the ring, nodes route signed `Message::App` payloads by DID across the overlay (including session-keyed E2E streams and Sphinx onion circuits in `rings-node`).
//!
//! # MessagePayload
//!
//! MSRP over WebRTC Data Channel is Published in Jan/2021, which is based on The Message Session Relay Protocol and its extension.
//!
//! To implement MSRP over WebRTC, it's necessary to handle SCTP transport of peer connection (text data channel based on SCTP).
//! For webrtc-rs, there is already an implementation. But unfortunately, it is not widely supported in the browser environment.
//! (We can modify web-sys to support it, it may be easy, but it still won't work in Firefox.)
//! So the best solution for message relay is to create a similar protocol to MSRP.
//!
//! The message relay protocol is similar to MSRP(RFC8873), except that it carries no hop history,
//! with one exception: connect signaling (`Message::Connect`) records the relays it crosses,
//! outside every signature and bounded by the hop budget, so its reply retraces them; inbound
//! validation refuses a path on any other message, and a path that names a node twice (#947).
//! Every relayed message carries a relay carrier `next_hop`, `destination`, `hop_budget`. A relay
//! node X that is the `next_hop` of a message for Z picks the next hop toward Z from its own
//! finger table, spends one unit of the hop budget, and re-signs the envelope; a message whose
//! budget is spent is dropped rather than forwarded, which is how a routing loop ends.
//!
//! When node Z receives the message it knows the origin from the transaction signature and the
//! last hop from the transport edge, nothing else about the route. Z responds by routing a report
//! back to the origin over the Ring the same way.
//!
//! # Delegated signing
//!
//! A delegator authorizes a generated delegatee key by signing a delegation proof. The delegatee
//! key signs messages on the delegator's behalf while that proof is valid. See [`delegation`] for
//! the `DelegationBuilder`, `Delegation`, and `DelegateeKey` APIs.

//! # WASM Supported
//! ```shell
//! cargo build -p rings-core --target=wasm32-unknown-unknown --features wasm --no-default-features
//! ```
#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

pub mod algebra;
pub use rings_crypto as crypto;
pub use rings_crypto::base58_check;
pub use rings_identity as identity;
pub use rings_identity::delegation;
pub mod dht;
pub mod dranking;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub mod dummy_simulation;
pub mod ecc;
pub mod error;
mod fair_admission;
pub mod lifecycle;
pub mod message;
#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
pub(crate) mod simulation;
pub use rings_storage as storage;
pub mod swarm;
pub use swarm::stabilization::StorageRepairOutcome;
#[cfg(test)]
mod tests;
pub mod utils;
pub use async_trait::async_trait;
pub use futures;
pub use rings_chunk as chunk;
pub mod consts;
/// Read-only inspection snapshots for runtime diagnostics.
pub mod inspect;
pub mod measure;
