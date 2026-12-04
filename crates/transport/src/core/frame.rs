//! Unified wire frame header shared by transport link signals and protocol payloads (`WIRE_VERSION = 7`).
//!
//! ```text
//!   frame        = MAGIC ‖ wire_version ‖ tag ‖ body
//!   MAGIC        = "RINGS\0"                      6 bytes, fixed forever
//!   wire_version = u16, big-endian                2 bytes, read before any body codec
//!   tag          = 0 Payload                      protocol uncompressed payload
//!                | 1 LinkControl                  protocol unsigned link-control (session lease)
//!                | 2 CompressedPayload            protocol LZ4-compressed payload
//!                | 3 Fragment                     protocol sub-signature payload fragment
//!                | 4 CreditSignal                 transport-only lane credit signal
//!                | 5 RawCustom                    opaque custom bytes without a protocol header
//! ```
//!
//! // Basis: LinkFrameWire (MAGIC ‖ WIRE_VERSION ‖ FrameTag ‖ body)
//! // Span: Covers every frame exchanged over a transport lane or out-of-band handshake.
//! // Minimality: Replaces nested `TransportMessage` + `FrameHeader` wrappers with a single 9-byte
//! //   header; canonical protocol frames (`tag in 0..=3`) pass through transport send/receive with
//! //   zero extra bytes and zero buffer copies.
//! // Tightness: `CreditSignal` (`tag = 4`) is private to the transport credit pump, while arbitrary
//! //   non-protocol bytes passed to `encode_custom_frame` are wrapped under `RawCustom` (`tag = 5`),
//! //   making `CreditSignal` unforgeable through public send APIs (`Law (only the pump signals)`).
//! // Law: For all `p: Bytes`, `decode_wire(encode_custom_frame(p)) == Admitted(p)`, and for every
//! //   canonical protocol frame `f` (`tag in 0..=3`), `encode_custom_frame(f) == f` (zero-copy).

use std::fmt;

use bytes::Bytes;

use crate::core::credit::LaneSignal;

/// Current wire protocol version of this build.
///
/// Bump rule: increments by at most 1 per release relative to the last shipped wire version when
/// any wire-observable encoding, transcript, or frame rule changes; pinned against deterministic
/// golden vectors in `rings-core`, `rings-node`, and `rings-turn-service`.
pub const WIRE_VERSION: u16 = 8;

/// Fixed 6-byte magic prefix opening every versioned Rings frame.
pub const FRAME_MAGIC: &[u8; 6] = b"RINGS\0";

/// Prefix shared by legacy pre-versioning frames (`"RINGS-PAYLOAD\0"` and `"RINGS-LINK\0"`).
const PRE_VERSIONING_OPENING: &[u8; 6] = b"RINGS-";

/// Width in bytes of [`WIRE_VERSION`] on the wire (`u16` big-endian).
const WIRE_VERSION_LEN: usize = 2;

/// Total byte length of the fixed frame header (`FRAME_MAGIC` + `WIRE_VERSION` + `tag`).
pub const FRAME_HEADER_LEN: usize = FRAME_MAGIC.len() + WIRE_VERSION_LEN + 1;

/// Protocol-layer frame kind carried in byte 8 of a canonical Rings frame (`0..=3`, `6`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    /// Uncompressed protocol message payload (`0`).
    Payload = 0,
    /// Unsigned protocol link-control signal (`1`, e.g. delegation digest lease).
    LinkControl = 1,
    /// LZ4-block-compressed protocol message payload (`2`).
    CompressedPayload = 2,
    /// Sub-signature link fragment of an oversized protocol payload (`3`).
    Fragment = 3,
    /// `ChaCha20-Poly1305`-encrypted inner protocol frame keyed by `Secp256k1MlKem768` (`6`, #1402).
    Encrypted = 6,
}

impl FrameKind {
    /// Return the wire discriminant byte for this protocol frame kind.
    pub const fn byte(self) -> u8 {
        match self {
            Self::Payload => 0,
            Self::LinkControl => 1,
            Self::CompressedPayload => 2,
            Self::Fragment => 3,
            Self::Encrypted => 6,
        }
    }

    /// Decode a protocol [`FrameKind`] from its wire discriminant byte (`0..=3`, `6`).
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Payload),
            1 => Some(Self::LinkControl),
            2 => Some(Self::CompressedPayload),
            3 => Some(Self::Fragment),
            6 => Some(Self::Encrypted),
            _ => None,
        }
    }
}

/// Complete set of wire frame tags recognized by the transport layer (`0..=6`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WireFrameTag {
    /// Canonical protocol frame (`0..=3`, `6`), carried through transport with zero re-wrapping.
    Protocol(FrameKind),
    /// Transport-private lane credit control frame (`4`).
    CreditSignal,
    /// Raw caller payload (`5`) for standalone transport sends not carrying a protocol header.
    RawCustom,
}

impl WireFrameTag {
    /// Return the single-byte wire tag.
    pub(crate) const fn byte(self) -> u8 {
        match self {
            Self::Protocol(kind) => kind.byte(),
            Self::CreditSignal => 4,
            Self::RawCustom => 5,
        }
    }

    /// Parse a wire tag byte.
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Protocol(FrameKind::Payload)),
            1 => Some(Self::Protocol(FrameKind::LinkControl)),
            2 => Some(Self::Protocol(FrameKind::CompressedPayload)),
            3 => Some(Self::Protocol(FrameKind::Fragment)),
            4 => Some(Self::CreditSignal),
            5 => Some(Self::RawCustom),
            6 => Some(Self::Protocol(FrameKind::Encrypted)),
            _ => None,
        }
    }
}

/// A peer's wire version as stated by an inbound frame header or handshake endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerWireVersion {
    /// Versioned wire protocol at the given number.
    Versioned(u16),
    /// Legacy peer from before wire versioning (`"RINGS-..."` frames or `None` endpoint version).
    BeforeVersioning,
}

impl PeerWireVersion {
    /// Return the numeric version, or `None` for [`Self::BeforeVersioning`].
    pub const fn number(self) -> Option<u16> {
        match self {
            Self::Versioned(version) => Some(version),
            Self::BeforeVersioning => None,
        }
    }

    /// Interpret an optional endpoint-reported version number.
    pub const fn reported(number: Option<u16>) -> Self {
        match number {
            Some(version) => Self::Versioned(version),
            None => Self::BeforeVersioning,
        }
    }

    /// Admit iff this version equals [`WIRE_VERSION`]; otherwise return [`Self::mismatch`].
    pub fn admit(self) -> Result<(), WireVersionMismatch> {
        if self == Self::Versioned(WIRE_VERSION) {
            Ok(())
        } else {
            Err(self.mismatch())
        }
    }

    /// Construct a [`WireVersionMismatch`] pairing [`WIRE_VERSION`] against `self`.
    pub const fn mismatch(self) -> WireVersionMismatch {
        WireVersionMismatch {
            ours: WIRE_VERSION,
            theirs: self,
        }
    }
}

impl fmt::Display for PeerWireVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Versioned(version) => write!(f, "{version}"),
            Self::BeforeVersioning => f.write_str("from before wire versioning"),
        }
    }
}

/// Version mismatch between this build's [`WIRE_VERSION`] and a peer's [`PeerWireVersion`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WireVersionMismatch {
    /// This build's [`WIRE_VERSION`].
    pub ours: u16,
    /// The remote peer's [`PeerWireVersion`].
    pub theirs: PeerWireVersion,
}

impl fmt::Display for WireVersionMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ours is {}, the peer's is {}", self.ours, self.theirs)
    }
}

impl std::error::Error for WireVersionMismatch {}

/// Reason a frame's 9-byte header could not be admitted as a protocol frame of [`WIRE_VERSION`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameHeaderError {
    /// Header lacked `FRAME_MAGIC`, was truncated, or carried a non-protocol/unknown tag byte.
    UnmarkedFrame,
    /// Header carried another wire version or pre-versioning `"RINGS-"` marker.
    IncompatibleWireVersion(WireVersionMismatch),
}

impl fmt::Display for FrameHeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmarkedFrame => f.write_str("frame lacks a valid Rings frame header"),
            Self::IncompatibleWireVersion(mismatch) => {
                write!(f, "incompatible wire version: {mismatch}")
            }
        }
    }
}

impl std::error::Error for FrameHeaderError {}

/// Failure reason when decoding an inbound transport wire frame.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum InboundFrameError {
    /// Frame lacked `FRAME_MAGIC`, was truncated, or carried an unknown tag byte.
    #[error("unmarked or unknown transport frame header")]
    UnmarkedFrame,
    /// Frame carried a wire version other than [`WIRE_VERSION`].
    #[error("incompatible wire version: {0}")]
    IncompatibleWireVersion(#[from] WireVersionMismatch),
    /// Credit signal payload failed `rings_codec` decoding or left trailing bytes.
    #[error("malformed credit signal: {0}")]
    MalformedCreditSignal(String),
}

/// Write `FRAME_MAGIC ‖ WIRE_VERSION ‖ tag ‖ body` into a single newly allocated [`Bytes`] buffer.
pub fn encode_frame_bytes(kind: FrameKind, body: &[u8]) -> Option<Bytes> {
    encode_tagged_bytes(WireFrameTag::Protocol(kind), body)
}

/// Write `FRAME_MAGIC ‖ WIRE_VERSION ‖ tag ‖ body` for any [`WireFrameTag`].
pub(crate) fn encode_tagged_bytes(tag: WireFrameTag, body: &[u8]) -> Option<Bytes> {
    let capacity = FRAME_HEADER_LEN.checked_add(body.len())?;
    let mut wire = Vec::with_capacity(capacity);
    wire.extend_from_slice(FRAME_MAGIC);
    wire.extend_from_slice(&WIRE_VERSION.to_be_bytes());
    wire.push(tag.byte());
    wire.extend_from_slice(body);
    Some(Bytes::from(wire))
}

/// Parse the 9-byte wire header of `bytes`, returning its [`WireFrameTag`] and body slice.
pub(crate) fn split_wire_frame(bytes: &[u8]) -> Result<(WireFrameTag, &[u8]), FrameHeaderError> {
    let Some(versioned) = bytes.strip_prefix(FRAME_MAGIC) else {
        return Err(if bytes.starts_with(PRE_VERSIONING_OPENING) {
            FrameHeaderError::IncompatibleWireVersion(PeerWireVersion::BeforeVersioning.mismatch())
        } else {
            FrameHeaderError::UnmarkedFrame
        });
    };
    let Some((version, rest)) = versioned.split_first_chunk::<WIRE_VERSION_LEN>() else {
        return Err(FrameHeaderError::UnmarkedFrame);
    };
    PeerWireVersion::Versioned(u16::from_be_bytes(*version))
        .admit()
        .map_err(FrameHeaderError::IncompatibleWireVersion)?;
    let Some((tag, body)) = rest.split_first() else {
        return Err(FrameHeaderError::UnmarkedFrame);
    };
    let tag = WireFrameTag::from_byte(*tag).ok_or(FrameHeaderError::UnmarkedFrame)?;
    Ok((tag, body))
}

/// Parse `bytes` as a protocol [`FrameKind`] (`0..=2`) and borrowed body slice.
pub fn split_protocol_frame(bytes: &[u8]) -> Result<(FrameKind, &[u8]), FrameHeaderError> {
    match split_wire_frame(bytes)? {
        (WireFrameTag::Protocol(kind), body) => Ok((kind, body)),
        (WireFrameTag::CreditSignal | WireFrameTag::RawCustom, _) => {
            Err(FrameHeaderError::UnmarkedFrame)
        }
    }
}

/// Return whether `bytes` begins with `FRAME_MAGIC ‖ WIRE_VERSION ‖ tag` for a canonical protocol
/// [`FrameKind`] (`0..=2`).
pub fn is_canonical_protocol_frame(bytes: &[u8]) -> bool {
    matches!(split_wire_frame(bytes), Ok((WireFrameTag::Protocol(_), _)))
}

/// Return the exact wire length produced by [`encode_custom_frame`] for `payload`.
///
/// Canonical protocol frames (`tag in 0..=2`) travel on the wire verbatim (`0` overhead bytes);
/// raw payloads without a canonical protocol header gain the 9-byte `RawCustom` header.
pub fn custom_frame_wire_len(payload: &[u8]) -> Option<usize> {
    if is_canonical_protocol_frame(payload) {
        Some(payload.len())
    } else {
        FRAME_HEADER_LEN.checked_add(payload.len())
    }
}

/// Encode `payload` into its wire representation on a transport lane.
///
/// Canonical protocol frames (`tag in 0..=3`) return `payload` unchanged with zero allocation and
/// zero copy (`Bytes` clone); arbitrary raw payloads are framed under `WireFrameTag::RawCustom`
/// so `CreditSignal` (`tag = 4`) can never be forged by a custom send.
pub fn encode_custom_frame(payload: Bytes) -> Option<Bytes> {
    if is_canonical_protocol_frame(&payload) {
        Some(payload)
    } else {
        encode_tagged_bytes(WireFrameTag::RawCustom, &payload)
    }
}

/// Encode a transport-private [`LaneSignal`] credit control frame (`tag = 4`).
#[cfg_attr(
    not(any(feature = "native-webrtc", feature = "web-sys-webrtc", test)),
    allow(dead_code)
)]
pub(crate) fn encode_credit_frame(signal: &LaneSignal) -> rings_codec::Result<Bytes> {
    let body = rings_codec::serialize(signal)?;
    let mut wire = Vec::with_capacity(FRAME_HEADER_LEN.saturating_add(body.len()));
    wire.extend_from_slice(FRAME_MAGIC);
    wire.extend_from_slice(&WIRE_VERSION.to_be_bytes());
    wire.push(WireFrameTag::CreditSignal.byte());
    wire.extend_from_slice(&body);
    Ok(Bytes::from(wire))
}

/// Decoded inbound transport wire frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DecodedTransportFrame {
    /// Protocol or custom payload delivered to the application callback (zero-copy [`Bytes`]).
    Custom(Bytes),
    /// Transport credit signal applied immediately to [`crate::callback::link_credit::LinkCredit`].
    Credit(LaneSignal),
}

/// Decode one raw wire datagram arriving on a transport lane.
///
/// Canonical protocol frames (`tag in 0..=3`) return `raw` verbatim (zero copy); `RawCustom`
/// frames (`tag = 5`) slice off the 9-byte header (`raw.slice(FRAME_HEADER_LEN..)`, zero copy);
/// `CreditSignal` frames (`tag = 4`) deserialize their [`LaneSignal`] body.
pub(crate) fn decode_transport_frame(
    raw: Bytes,
) -> Result<DecodedTransportFrame, InboundFrameError> {
    let (tag, body) = split_wire_frame(&raw).map_err(|err| match err {
        FrameHeaderError::UnmarkedFrame => InboundFrameError::UnmarkedFrame,
        FrameHeaderError::IncompatibleWireVersion(mismatch) => {
            InboundFrameError::IncompatibleWireVersion(mismatch)
        }
    })?;
    match tag {
        WireFrameTag::Protocol(_) => Ok(DecodedTransportFrame::Custom(raw)),
        WireFrameTag::RawCustom => Ok(DecodedTransportFrame::Custom(raw.slice(FRAME_HEADER_LEN..))),
        WireFrameTag::CreditSignal => {
            let (signal, remaining) = rings_codec::deserialize_prefix::<LaneSignal>(body)
                .map_err(|err| InboundFrameError::MalformedCreditSignal(err.to_string()))?;
            if !remaining.is_empty() {
                return Err(InboundFrameError::MalformedCreditSignal(format!(
                    "trailing bytes: {} remaining of {}",
                    remaining.len(),
                    body.len()
                )));
            }
            Ok(DecodedTransportFrame::Credit(signal))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::core::credit::LaneSignal;

    /// Environment variable overriding the PRNG seed for decode-boundary tests.
    const SEED_ENV: &str = "RINGS_DECODE_BOUNDARY_SEED";
    /// Environment variable overriding the number of generated cases.
    const CASES_ENV: &str = "RINGS_DECODE_BOUNDARY_CASES";
    /// Default number of cases run in standard unit test runs.
    const DEFAULT_CASES: usize = 256;

    #[test]
    fn generated_transport_frame_decode_boundary_inputs_are_total() {
        let mut state = boundary_seed("transport-frame");
        let cases = std::env::var(CASES_ENV)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|c| c.clamp(1, 50_000))
            .unwrap_or(DEFAULT_CASES);
        eprintln!("{SEED_ENV}={state} {CASES_ENV}={cases} target=transport-frame");

        for _ in 0..cases {
            let raw = random_bytes(&mut state, 1024);
            let _ = split_protocol_frame(&raw);
            let _ = decode_transport_frame(Bytes::from(raw.clone()));
            if let Some(encoded) = encode_custom_frame(Bytes::from(raw.clone())) {
                assert_eq!(
                    decode_transport_frame(encoded),
                    Ok(DecodedTransportFrame::Custom(Bytes::from(raw))),
                );
            }
            let signal = LaneSignal::Credit {
                limit: next_u64(&mut state) % 64,
                generation: next_u64(&mut state) % 16,
            };
            if let Ok(credit_wire) = encode_credit_frame(&signal) {
                let mut mutated = credit_wire.to_vec();
                if next_u64(&mut state).is_multiple_of(2) && !mutated.is_empty() {
                    let idx = usize::try_from(next_u64(&mut state)).unwrap_or(0) % mutated.len();
                    if let Some(slot) = mutated.get_mut(idx) {
                        *slot ^= u8::try_from(next_u64(&mut state) & 0xff).unwrap_or(1);
                    }
                }
                let _ = decode_transport_frame(Bytes::from(mutated));
            }
        }
    }

    /// Derive a deterministic initial state from `RINGS_DECODE_BOUNDARY_SEED` or wall clock.
    fn boundary_seed(label: &str) -> u64 {
        let base = std::env::var(SEED_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or_else(|| {
                let dur = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or(Duration::ZERO);
                u64::try_from(dur.as_nanos()).unwrap_or(dur.as_secs())
                    ^ u64::from(std::process::id())
            });
        label
            .bytes()
            .fold(base, |acc, b| splitmix64(acc ^ u64::from(b)))
    }

    /// Advance a SplitMix64 generator by one step.
    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    /// Pull the next pseudo-random `u64`.
    fn next_u64(state: &mut u64) -> u64 {
        *state = splitmix64(*state);
        *state
    }

    /// Generate up to `max_len` pseudo-random bytes.
    fn random_bytes(state: &mut u64, max_len: usize) -> Vec<u8> {
        let cap = u64::try_from(max_len.saturating_add(1)).unwrap_or(1).max(1);
        let len = usize::try_from(next_u64(state) % cap).unwrap_or(0);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(u8::try_from(next_u64(state) & 0xff).unwrap_or(0));
        }
        out
    }
}
