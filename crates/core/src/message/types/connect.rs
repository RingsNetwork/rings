//! Canonical connect-signaling wire types (`ConnectNode`, `ConnectLinkKem`, `ConnectStep`,
//! `ContinuationStep`, and `DhtProtocolMode`).

use bytes::Bytes;
use rings_transport::core::transport::MAX_HANDSHAKE_STEPS;
use serde::Deserialize;
use serde::Serialize;

use crate::consts::MAX_HANDSHAKE_BYTES;
use crate::crypto::hybrid::kem::Secp256k1MlKem768Ciphertext;
use crate::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use crate::dht::RelayCustody;
use crate::error::Error;
use crate::error::Result;
use crate::swarm::link_crypto::LINK_KEY_CONFIRM_BYTES;

/// DHT protocol mode that must match before two peers join the same DHT.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Eq, PartialEq)]
pub struct DhtProtocolMode {
    /// The network_id is used to distinguish different networks.
    /// Use 1 for main network.
    pub network_id: u32,
    /// Storage redundancy required by this DHT protocol mode.
    pub storage_redundancy: u16,
    /// Storage virtual-node positions required by this DHT protocol mode.
    pub dht_virtual_nodes: u16,
}

impl DhtProtocolMode {
    /// Build a DHT protocol mode descriptor.
    pub const fn new(network_id: u32, storage_redundancy: u16, dht_virtual_nodes: u16) -> Self {
        Self {
            network_id,
            storage_redundancy,
            dht_virtual_nodes,
        }
    }

    /// Return whether both descriptors name the same DHT protocol.
    pub fn matches(self, expected: Self) -> bool {
        self == expected
    }
}

/// Decode a connect-signaling binary handshake payload, refusing one above
/// [`MAX_HANDSHAKE_BYTES`] (#1130, #1291).
fn deserialize_connect_handshake<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Bytes, D::Error> {
    let handshake = Bytes::deserialize(deserializer)?;
    if handshake.len() > MAX_HANDSHAKE_BYTES {
        return Err(serde::de::Error::custom(Error::HandshakeAboveMax(
            handshake.len(),
        )));
    }
    Ok(handshake)
}

/// Validated multi-round handshake continuation header (`|Rep| == |Spec|`).
///
/// Invariants enforced at construction and deserialization:
/// 1. `1 <= step_index < MAX_HANDSHAKE_STEPS` (`1..=9`),
/// 2. `!(step_index == 1 && final_step)` (canonically represented as [`ConnectStep::FinalAnswer`]),
/// 3. `!(step_index + 1 == MAX_HANDSHAKE_STEPS && !final_step)` (the last permitted step must be final).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ContinuationStep {
    /// Zero-based handshake step ordinal (`1..MAX_HANDSHAKE_STEPS`).
    step_index: u8,
    /// Whether this step concludes outbound signaling (`SendFinal`).
    final_step: bool,
    /// Responder-minted 128-bit handshake session correlation identifier.
    session_id: [u8; 16],
}

/// Serde wire mirror of [`ContinuationStep`] validated on deserialization.
#[derive(Deserialize)]
#[serde(rename = "ContinuationStep")]
struct ContinuationStepWire {
    /// Zero-based handshake step ordinal.
    step_index: u8,
    /// Whether this step concludes outbound signaling.
    final_step: bool,
    /// Responder-minted 128-bit handshake session correlation identifier.
    session_id: [u8; 16],
}

impl<'de> Deserialize<'de> for ContinuationStep {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let wire = ContinuationStepWire::deserialize(deserializer)?;
        Self::new(wire.step_index, wire.final_step, wire.session_id)
            .map_err(serde::de::Error::custom)
    }
}

impl ContinuationStep {
    /// Construct a validated [`ContinuationStep`].
    pub fn new(step_index: u8, final_step: bool, session_id: [u8; 16]) -> Result<Self> {
        if step_index == 0 || step_index >= MAX_HANDSHAKE_STEPS {
            return Err(Error::InvalidMessage(format!(
                "continuation step_index {step_index} outside 1..{MAX_HANDSHAKE_STEPS}"
            )));
        }
        if step_index == 1 && final_step {
            return Err(Error::InvalidMessage(
                "non-canonical ContinuationStep for (1, final_step = true); use ConnectStep::FinalAnswer"
                    .to_string(),
            ));
        }
        if !final_step && step_index.saturating_add(1) >= MAX_HANDSHAKE_STEPS {
            return Err(Error::InvalidMessage(format!(
                "non-final handshake step {step_index} exceeds MAX_HANDSHAKE_STEPS ({MAX_HANDSHAKE_STEPS})"
            )));
        }
        Ok(Self {
            step_index,
            final_step,
            session_id,
        })
    }

    /// Zero-based handshake step ordinal (`1..MAX_HANDSHAKE_STEPS`).
    pub const fn step_index(self) -> u8 {
        self.step_index
    }

    /// Whether this step concludes outbound signaling.
    pub const fn is_final(self) -> bool {
        self.final_step
    }

    /// Responder-minted 128-bit session correlation identifier.
    pub const fn session_id(self) -> [u8; 16] {
        self.session_id
    }
}

/// Canonical step header of a [`ConnectNode`] signaling frame (`0..MAX_HANDSHAKE_STEPS`).
///
/// Even steps (`0, 2, 4, 6`) are initiator steps; odd steps (`1, 3, 5, 7`) are responder steps.
/// Standard 2-step WebRTC offers (`InitialOffer`) and answers (`FinalAnswer`), as well as 1-step
/// offers (`OneStepOffer`), encode in a single discriminant byte (`0`, `1`, `2`) without carrying
/// a redundant `Option<[u8; 16]>` tag.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ConnectStep {
    /// Step `0`, `final_step = false`, `session_id = None` (standard 2+-step initial offer).
    InitialOffer,
    /// Step `0`, `final_step = true`, `session_id = None` (1-step announce).
    OneStepOffer,
    /// Step `1`, `final_step = true`, `session_id = None` (standard 2-step final answer).
    FinalAnswer,
    /// Multi-round step (`1 <= step_index < MAX_HANDSHAKE_STEPS`, not `(1, true)`) carrying a
    /// mandatory responder-minted `session_id`.
    Continuation(ContinuationStep),
}

impl ConnectStep {
    /// Construct a step-`0` header (`OneStepOffer` when `final_step`, else `InitialOffer`).
    pub const fn initial(final_step: bool) -> Self {
        if final_step {
            Self::OneStepOffer
        } else {
            Self::InitialOffer
        }
    }

    /// Construct a validated multi-round continuation step.
    pub fn continuation(step_index: u8, final_step: bool, session_id: [u8; 16]) -> Result<Self> {
        ContinuationStep::new(step_index, final_step, session_id).map(Self::Continuation)
    }

    /// Construct a responder final step replying to `inbound_step` (`FinalAnswer` at step `1`,
    /// or `Continuation` at odd steps `>= 3`).
    pub fn responder_final(inbound_step: u8, inbound_session_id: Option<[u8; 16]>) -> Result<Self> {
        let outbound_step = inbound_step.saturating_add(1);
        if outbound_step == 1 {
            return Ok(Self::FinalAnswer);
        }
        let sid = inbound_session_id.ok_or_else(|| {
            Error::InvalidMessage(format!(
                "responder final step {outbound_step} missing session_id"
            ))
        })?;
        Self::continuation(outbound_step, true, sid)
    }

    /// Zero-based handshake step ordinal (`0..MAX_HANDSHAKE_STEPS`).
    pub const fn step_index(self) -> u8 {
        match self {
            Self::InitialOffer | Self::OneStepOffer => 0,
            Self::FinalAnswer => 1,
            Self::Continuation(cont) => cont.step_index(),
        }
    }

    /// Whether this step concludes outbound signaling for the sender.
    pub const fn is_final(self) -> bool {
        match self {
            Self::InitialOffer => false,
            Self::OneStepOffer | Self::FinalAnswer => true,
            Self::Continuation(cont) => cont.is_final(),
        }
    }

    /// Optional 128-bit session correlation identifier (`Some` iff [`Self::Continuation`]).
    pub const fn session_id(self) -> Option<[u8; 16]> {
        match self {
            Self::InitialOffer | Self::OneStepOffer | Self::FinalAnswer => None,
            Self::Continuation(cont) => Some(cont.session_id()),
        }
    }

    /// Whether this is an initial step-`0` offer (`InitialOffer` or `OneStepOffer`).
    pub const fn is_initial_offer(self) -> bool {
        matches!(self, Self::InitialOffer | Self::OneStepOffer)
    }

    /// Whether this is an initiator step (even `step_index`: `0, 2, 4, 6`).
    pub const fn is_initiator_step(self) -> bool {
        self.step_index().is_multiple_of(2)
    }

    /// Whether this is a responder step (odd `step_index`: `1, 3, 5, 7`).
    pub const fn is_responder_step(self) -> bool {
        !self.is_initiator_step()
    }

    /// Tightness bijection predicate between [`ConnectStep`] and [`ConnectLinkKem`]:
    /// - [`Self::InitialOffer`] carries [`ConnectLinkKem::Offer`],
    /// - [`Self::FinalAnswer`] or step-`1` [`Self::Continuation`] carries [`ConnectLinkKem::Answer`],
    /// - [`Self::OneStepOffer`] or [`Self::Continuation`] at `step_index >= 2` carries [`ConnectLinkKem::None`].
    pub const fn matches_link_kem(self, link_kem: &ConnectLinkKem) -> bool {
        match (self, link_kem) {
            (Self::InitialOffer, ConnectLinkKem::Offer(_)) => true,
            (Self::FinalAnswer, ConnectLinkKem::Answer(_)) => true,
            (Self::Continuation(cont), ConnectLinkKem::Answer(_)) if cont.step_index() == 1 => true,
            (Self::OneStepOffer, ConnectLinkKem::None) => true,
            (Self::Continuation(cont), ConnectLinkKem::None) if cont.step_index() >= 2 => true,
            _ => false,
        }
    }
}

/// Step-`1` responder hybrid KEM answer carrying the encapsulation ciphertext and its `32`-byte
/// key-confirmation tag (`#1402`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LinkKemAnswer {
    /// Hybrid `Secp256k1MlKem768` encapsulation ciphertext.
    pub ciphertext: Secp256k1MlKem768Ciphertext,
    /// `32`-byte HKDF-derived key-confirmation tag proving the responder derived the same link
    /// root secret over `(network_id, initiator_did, responder_did, offer_pk, ciphertext)`.
    pub confirm_tag: [u8; LINK_KEY_CONFIRM_BYTES],
}

/// 1-RTT post-quantum hybrid `Secp256k1MlKem768` key-encapsulation material carried inline inside
/// [`ConnectNode`] (`#928`, `#1402`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ConnectLinkKem {
    /// No KEM material (`ConnectStep::OneStepOffer` or continuation `step_index >= 2`).
    None,
    /// Step-`0` initiator ephemeral hybrid KEM public key (`ConnectStep::InitialOffer`).
    Offer(Secp256k1MlKem768PublicKey),
    /// Step-`1` responder hybrid KEM ciphertext and key-confirmation tag (`ConnectStep::FinalAnswer`
    /// or step-`1` continuation).
    Answer(LinkKemAnswer),
}

/// Unified connect-signaling message (`Message::Connect`) for both initiator offers/continuations
/// (even `step.step_index()`) and responder answers/continuations (odd `step.step_index()`).
///
/// Wire law: the codec writes a struct as its fields in declaration order with no framing, so
/// `{step, handshake, dht_protocol_mode, relay_custody, link_kem}` encodes byte-for-byte as
/// `{step, handshake, network_id, storage_redundancy, dht_virtual_nodes, relay_custody, link_kem}`,
/// and deserialization enforces `step.matches_link_kem(&link_kem)`.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ConnectNode {
    /// Canonical handshake step header.
    pub(crate) step: ConnectStep,
    /// Opaque binary transport handshake payload (at most [`MAX_HANDSHAKE_BYTES`] bytes).
    pub(crate) handshake: Bytes,
    /// The DHT protocol the sender runs; the peer admits only a matching one.
    pub(crate) dht_protocol_mode: DhtProtocolMode,
    /// Whether the sender holds relay mail; relay custody moves past one that does not.
    pub(crate) relay_custody: RelayCustody,
    /// 1-RTT hybrid `Secp256k1MlKem768` link key-encapsulation material bound to `step`.
    pub(crate) link_kem: ConnectLinkKem,
}

/// Serde wire mirror of [`ConnectNode`] validated on deserialization.
#[derive(Deserialize)]
#[serde(rename = "ConnectNode")]
struct ConnectNodeWire {
    /// Canonical handshake step header.
    step: ConnectStep,
    /// Bounded transport handshake bytes.
    #[serde(deserialize_with = "deserialize_connect_handshake")]
    handshake: Bytes,
    /// Sender's DHT protocol mode.
    dht_protocol_mode: DhtProtocolMode,
    /// Sender's relay custody flag.
    relay_custody: RelayCustody,
    /// Hybrid link KEM material.
    link_kem: ConnectLinkKem,
}

impl<'de> Deserialize<'de> for ConnectNode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let wire = ConnectNodeWire::deserialize(deserializer)?;
        let node = Self {
            step: wire.step,
            handshake: wire.handshake,
            dht_protocol_mode: wire.dht_protocol_mode,
            relay_custody: wire.relay_custody,
            link_kem: wire.link_kem,
        };
        node.validate_link_kem().map_err(serde::de::Error::custom)?;
        Ok(node)
    }
}

impl ConnectNode {
    /// Construct a [`ConnectNode`] after verifying `handshake.len() <= MAX_HANDSHAKE_BYTES` and
    /// `step.matches_link_kem(&link_kem)`.
    pub fn try_new(
        step: ConnectStep,
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
        link_kem: ConnectLinkKem,
    ) -> Result<Self> {
        let handshake = handshake.into();
        if handshake.len() > MAX_HANDSHAKE_BYTES {
            return Err(Error::HandshakeAboveMax(handshake.len()));
        }
        let node = Self {
            step,
            handshake,
            dht_protocol_mode,
            relay_custody,
            link_kem,
        };
        node.validate_link_kem()?;
        Ok(node)
    }

    /// Validate that `self.link_kem` satisfies the [`ConnectStep::matches_link_kem`] bijection.
    pub fn validate_link_kem(&self) -> Result<()> {
        if self.step.matches_link_kem(&self.link_kem) {
            Ok(())
        } else {
            Err(Error::InvalidMessage(format!(
                "ConnectNode step (index {}, final {}) mismatches link_kem variant",
                self.step.step_index(),
                self.step.is_final()
            )))
        }
    }

    /// Canonical handshake step header.
    pub const fn step(&self) -> ConnectStep {
        self.step
    }

    /// Borrow the binary transport handshake payload (`<= MAX_HANDSHAKE_BYTES`).
    pub const fn handshake(&self) -> &Bytes {
        &self.handshake
    }

    /// Return the sender's DHT protocol mode descriptor.
    pub const fn dht_protocol_mode(&self) -> DhtProtocolMode {
        self.dht_protocol_mode
    }

    /// Return the sender's relay custody capability flag.
    pub const fn relay_custody(&self) -> RelayCustody {
        self.relay_custody
    }

    /// Borrow the 1-RTT hybrid KEM payload bound to `self.step()`.
    pub const fn link_kem(&self) -> &ConnectLinkKem {
        &self.link_kem
    }

    /// Private raw constructor used only after invariants hold by construction or `try_new`.
    fn from_raw(
        step: ConnectStep,
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
        link_kem: ConnectLinkKem,
    ) -> Self {
        Self {
            step,
            handshake: handshake.into(),
            dht_protocol_mode,
            relay_custody,
            link_kem,
        }
    }

    /// Construct an unvalidated [`ConnectNode`] exclusively for wire-rejection unit tests.
    #[cfg(test)]
    pub(crate) fn new_unchecked_for_test(
        step: ConnectStep,
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
        link_kem: ConnectLinkKem,
    ) -> Self {
        Self::from_raw(step, handshake, dht_protocol_mode, relay_custody, link_kem)
    }

    /// Construct a standard 2+-step initial offer ([`ConnectStep::InitialOffer`]) carrying
    /// `kem_offer`.
    pub fn initial_offer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
        kem_offer: Secp256k1MlKem768PublicKey,
    ) -> Self {
        Self::from_raw(
            ConnectStep::InitialOffer,
            handshake,
            dht_protocol_mode,
            relay_custody,
            ConnectLinkKem::Offer(kem_offer),
        )
    }

    /// Construct a 1-step offer ([`ConnectStep::OneStepOffer`]).
    pub fn one_step_offer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self::from_raw(
            ConnectStep::OneStepOffer,
            handshake,
            dht_protocol_mode,
            relay_custody,
            ConnectLinkKem::None,
        )
    }

    /// Construct a final 2-step answer ([`ConnectStep::FinalAnswer`]) carrying `kem_answer`.
    pub fn final_answer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
        kem_answer: LinkKemAnswer,
    ) -> Self {
        Self::from_raw(
            ConnectStep::FinalAnswer,
            handshake,
            dht_protocol_mode,
            relay_custody,
            ConnectLinkKem::Answer(kem_answer),
        )
    }

    /// Deterministic valid [`Secp256k1MlKem768PublicKey`] fixture for unit and golden tests.
    #[cfg(test)]
    pub(crate) fn test_kem_offer() -> Secp256k1MlKem768PublicKey {
        use rand::SeedableRng;
        let mut rng = rand_hc::Hc128Rng::seed_from_u64(0x1402_0ffe);
        crate::crypto::hybrid::kem::Secp256k1MlKem768SecretKey::random_with_rng(&mut rng)
            .expect("deterministic test KEM offer secret key")
            .public_key()
            .expect("deterministic test KEM offer public key")
    }

    /// Deterministic valid [`LinkKemAnswer`] fixture for unit and golden tests.
    #[cfg(test)]
    pub(crate) fn test_kem_answer() -> LinkKemAnswer {
        use rand::SeedableRng;
        let mut rng = rand_hc::Hc128Rng::seed_from_u64(0x1402_a55e);
        let pk = Self::test_kem_offer();
        let (ciphertext, root_secret) = pk
            .encapsulate_with_rng(b"rings-core:test-kem-answer", &mut rng)
            .expect("deterministic test KEM answer ciphertext");
        let confirm_tag = crate::swarm::link_crypto::derive_key_confirm_tag_for_test(
            b"rings-core:test-kem-answer",
            &root_secret,
        );
        LinkKemAnswer {
            ciphertext,
            confirm_tag,
        }
    }
}
