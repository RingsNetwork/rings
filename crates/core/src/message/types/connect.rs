//! Canonical connect-signaling wire types (`ConnectNode`, `ConnectStep`, `ContinuationStep`,
//! and `DhtProtocolMode`).

use bytes::Bytes;
use rings_transport::core::transport::MAX_HANDSHAKE_STEPS;
use serde::Deserialize;
use serde::Serialize;

use crate::consts::MAX_HANDSHAKE_BYTES;
use crate::dht::RelayCustody;
use crate::error::Error;
use crate::error::Result;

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
/// 1. `1 <= step_index < MAX_HANDSHAKE_STEPS` (`1..=7`),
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
}

/// Unified connect-signaling message (`Message::Connect`) for both initiator offers/continuations
/// (even `step.step_index()`) and responder answers/continuations (odd `step.step_index()`).
///
/// Wire law: the codec writes a struct as its fields in declaration order with no framing, so
/// `{step, handshake, dht_protocol_mode, relay_custody}` encodes byte-for-byte as
/// `{step, handshake, network_id, storage_redundancy, dht_virtual_nodes, relay_custody}`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ConnectNode {
    /// Canonical handshake step header.
    pub step: ConnectStep,
    /// Opaque binary transport handshake payload (at most [`MAX_HANDSHAKE_BYTES`] bytes).
    #[serde(deserialize_with = "deserialize_connect_handshake")]
    pub handshake: Bytes,
    /// The DHT protocol the sender runs; the peer admits only a matching one.
    pub dht_protocol_mode: DhtProtocolMode,
    /// Whether the sender holds relay mail; relay custody moves past one that does not.
    pub relay_custody: RelayCustody,
}

impl ConnectNode {
    /// Construct a [`ConnectNode`] after verifying `handshake.len() <= MAX_HANDSHAKE_BYTES`.
    pub fn try_new(
        step: ConnectStep,
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Result<Self> {
        let handshake = handshake.into();
        if handshake.len() > MAX_HANDSHAKE_BYTES {
            return Err(Error::HandshakeAboveMax(handshake.len()));
        }
        Ok(Self {
            step,
            handshake,
            dht_protocol_mode,
            relay_custody,
        })
    }

    /// Construct a [`ConnectNode`] for an explicit [`ConnectStep`].
    pub fn new(
        step: ConnectStep,
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self {
            step,
            handshake: handshake.into(),
            dht_protocol_mode,
            relay_custody,
        }
    }

    /// Construct a standard 2+-step initial offer ([`ConnectStep::InitialOffer`]).
    pub fn initial_offer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self::new(
            ConnectStep::InitialOffer,
            handshake,
            dht_protocol_mode,
            relay_custody,
        )
    }

    /// Construct a 1-step offer ([`ConnectStep::OneStepOffer`]).
    pub fn one_step_offer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self::new(
            ConnectStep::OneStepOffer,
            handshake,
            dht_protocol_mode,
            relay_custody,
        )
    }

    /// Construct a final 2-step answer ([`ConnectStep::FinalAnswer`]).
    pub fn final_answer(
        handshake: impl Into<Bytes>,
        dht_protocol_mode: DhtProtocolMode,
        relay_custody: RelayCustody,
    ) -> Self {
        Self::new(
            ConnectStep::FinalAnswer,
            handshake,
            dht_protocol_mode,
            relay_custody,
        )
    }
}
