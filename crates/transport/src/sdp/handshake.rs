//! Bounded WebRTC SDP handshake framing and multi-step state machine (#1410).
//!
//! Each `Message::Connect` signaling frame caps its `handshake` step payload at
//! [`DEFAULT_MAX_HANDSHAKE_STEP_BYTES`] (`1,800` bytes) so the widest post-quantum keyed-link
//! control frame fits whole below the `16,384`-byte browser WebRTC data-channel floor. Real
//! multi-candidate WebRTC session descriptions can reach up to [`MAX_SDP_HANDSHAKE_BYTES`]
//! (`4,096` bytes).
//!
//! Basis of SDP step encodings (`Span == UTF-8 SDPs of 0..=4096 bytes`):
//! - **Raw UTF-8 (`<= 1,800` bytes, non-NUL leading byte)**: transmitted verbatim in 1 step,
//!   preserving byte-for-byte wire compatibility with compact SDPs and golden vectors.
//! - **Single-step LZ4 (`\0LZ4` + `u16` raw byte length + LZ4 block, `<= 1,800` bytes)**:
//!   compresses multi-candidate `1,801..=4,096`-byte SDPs into a single signaling step so both
//!   `Swarm::connect` and 2-step `create_offer` / `answer_offer` / `accept_answer` callers finish
//!   in one round-trip. Decompression validates `raw_len in 1..=4096` before allocating.
//! - **Multi-step chunk fallback (`\0SDP` + `[index, total]` + slice, paired with `\0ACK` + `[index]`)**:
//!   carries incompressible `<= 4,096`-byte SDPs across `2..=3` chunks within
//!   [`MAX_HANDSHAKE_STEPS`](crate::core::transport::MAX_HANDSHAKE_STEPS) (`<= 10` total steps).

use bytes::Bytes;

use super::effective_max_message_size;
use crate::core::transport::DEFAULT_MAX_HANDSHAKE_STEP_BYTES;
use crate::error::Error;
use crate::error::Result;

/// Maximum uncompressed UTF-8 WebRTC SDP size supported across a handshake (`4,096` bytes).
pub const MAX_SDP_HANDSHAKE_BYTES: usize = 4_096;

/// Header byte length of `\0LZ4` (`4` magic + `2` LE raw length) and `\0SDP` (`4` magic + `2` counts).
const BINARY_FRAME_HEADER_BYTES: usize = 6;

/// Maximum raw SDP slice carried in one `\0SDP` chunk (`1,794` bytes).
const MAX_CHUNK_DATA_BYTES: usize = DEFAULT_MAX_HANDSHAKE_STEP_BYTES - BINARY_FRAME_HEADER_BYTES;

/// Maximum number of `\0SDP` chunks needed to carry [`MAX_SDP_HANDSHAKE_BYTES`] (`3`).
const MAX_SDP_CHUNKS: u8 = 3;

const _: () = assert!(
    (MAX_SDP_CHUNKS as usize) * MAX_CHUNK_DATA_BYTES >= MAX_SDP_HANDSHAKE_BYTES,
    "MAX_SDP_CHUNKS must cover MAX_SDP_HANDSHAKE_BYTES within DEFAULT_MAX_HANDSHAKE_STEP_BYTES"
);

/// Decoded representation of a single inbound SDP handshake step frame.
#[derive(Debug, PartialEq, Eq)]
enum InboundFrame<'a> {
    /// Complete uncompressed or LZ4-decompressed UTF-8 SDP text.
    CompleteSdp(String),
    /// One slice of a multi-step chunked SDP transfer.
    Chunk {
        /// Zero-based chunk ordinal (`0..total`).
        index: u8,
        /// Total chunk count (`2..=MAX_SDP_CHUNKS`).
        total: u8,
        /// Raw UTF-8 byte slice belonging to this chunk.
        data: &'a [u8],
    },
    /// Receiver acknowledgment for a non-final chunk (`0..total - 1`).
    Ack(u8),
}

/// Encode a UTF-8 `sdp` (`<= MAX_SDP_HANDSHAKE_BYTES`) into `1..=3` step payloads, each bounded by
/// [`DEFAULT_MAX_HANDSHAKE_STEP_BYTES`].
pub fn encode_sdp_steps(sdp: &str) -> Result<Vec<Bytes>> {
    let raw = sdp.as_bytes();
    if raw.len() > MAX_SDP_HANDSHAKE_BYTES {
        return Err(Error::LocalHandshakeGenerationError(format!(
            "local SDP handshake of {} bytes exceeds {MAX_SDP_HANDSHAKE_BYTES}-byte ceiling",
            raw.len()
        )));
    }
    if raw.len() <= DEFAULT_MAX_HANDSHAKE_STEP_BYTES && !matches!(raw.first(), Some(0)) {
        return Ok(vec![Bytes::copy_from_slice(raw)]);
    }

    let compressed = lz4_flex::block::compress(raw);
    if BINARY_FRAME_HEADER_BYTES.saturating_add(compressed.len())
        <= DEFAULT_MAX_HANDSHAKE_STEP_BYTES
    {
        let raw_len = u16::try_from(raw.len()).map_err(|_| {
            Error::LocalHandshakeGenerationError("SDP length overflows u16".to_string())
        })?;
        let [lo, hi] = raw_len.to_le_bytes();
        let mut frame = Vec::with_capacity(BINARY_FRAME_HEADER_BYTES + compressed.len());
        frame.extend_from_slice(&[0, b'L', b'Z', b'4', lo, hi]);
        frame.extend_from_slice(&compressed);
        return Ok(vec![Bytes::from(frame)]);
    }

    let chunk_cap = if raw.len() <= MAX_CHUNK_DATA_BYTES {
        (raw.len() / 2).max(1)
    } else {
        MAX_CHUNK_DATA_BYTES
    };
    let slices: Vec<&[u8]> = raw.chunks(chunk_cap).collect();
    let total = u8::try_from(slices.len()).map_err(|_| {
        Error::LocalHandshakeGenerationError("SDP chunk count overflows u8".to_string())
    })?;
    if !(2..=MAX_SDP_CHUNKS).contains(&total) {
        return Err(Error::LocalHandshakeGenerationError(format!(
            "SDP chunk count {total} outside 2..={MAX_SDP_CHUNKS}"
        )));
    }

    let mut out = Vec::with_capacity(slices.len());
    for (idx, slice) in slices.into_iter().enumerate() {
        let idx_u8 = u8::try_from(idx).map_err(|_| {
            Error::LocalHandshakeGenerationError("SDP chunk index overflows u8".to_string())
        })?;
        let mut frame = Vec::with_capacity(BINARY_FRAME_HEADER_BYTES + slice.len());
        frame.extend_from_slice(&[0, b'S', b'D', b'P', idx_u8, total]);
        frame.extend_from_slice(slice);
        out.push(Bytes::from(frame));
    }
    Ok(out)
}

/// Decode a single-step SDP payload (either raw UTF-8 or `\0LZ4`-compressed) into its UTF-8 SDP
/// string.
pub fn decode_sdp_step(payload: &[u8]) -> Result<String> {
    match decode_inbound_frame(payload, MAX_SDP_HANDSHAKE_BYTES)? {
        InboundFrame::CompleteSdp(sdp) => Ok(sdp),
        InboundFrame::Chunk { .. } | InboundFrame::Ack(_) => Err(Error::RemoteHandshakeApplyError(
            "expected a single-step SDP payload, got multi-step chunk frame".to_string(),
        )),
    }
}

/// Validate a wire inbound handshake step payload before allocating or mutating a peer slot.
pub fn validate_inbound_sdp_step(step_index: u8, payload: &[u8]) -> Result<()> {
    if payload.len() > DEFAULT_MAX_HANDSHAKE_STEP_BYTES {
        return Err(Error::RemoteHandshakeApplyError(format!(
            "inbound SDP handshake step of {} bytes exceeds {DEFAULT_MAX_HANDSHAKE_STEP_BYTES}-byte step limit",
            payload.len()
        )));
    }
    match decode_inbound_frame(payload, DEFAULT_MAX_HANDSHAKE_STEP_BYTES)? {
        InboundFrame::CompleteSdp(sdp) => effective_max_message_size(&sdp).map(|_| ()),
        InboundFrame::Chunk { index, total, .. } => {
            if step_index == 0 && index != 0 {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "initial SDP offer chunk must start at index 0, got {index}/{total}"
                )));
            }
            Ok(())
        }
        InboundFrame::Ack(_) => {
            if step_index == 0 {
                return Err(Error::RemoteHandshakeApplyError(
                    "initial handshake step 0 cannot carry an SDP chunk ACK".to_string(),
                ));
            }
            Ok(())
        }
    }
}

/// Decode an `\0LZ4` payload into a validated UTF-8 SDP string after bounding `raw_len`.
fn decode_lz4_sdp(lo: u8, hi: u8, compressed: &[u8]) -> Result<String> {
    let raw_len = usize::from(u16::from_le_bytes([lo, hi]));
    if !(1..=MAX_SDP_HANDSHAKE_BYTES).contains(&raw_len) {
        return Err(Error::RemoteHandshakeApplyError(format!(
            "compressed SDP uncompressed length {raw_len} outside 1..={MAX_SDP_HANDSHAKE_BYTES}"
        )));
    }
    let mut raw = vec![0u8; raw_len];
    let written = lz4_flex::block::decompress_into(compressed, &mut raw).map_err(|err| {
        Error::RemoteHandshakeApplyError(format!("invalid LZ4 SDP handshake payload: {err}"))
    })?;
    if written != raw_len {
        return Err(Error::RemoteHandshakeApplyError(format!(
            "LZ4 SDP handshake length mismatch: header declared {raw_len}, decoded {written}"
        )));
    }
    String::from_utf8(raw).map_err(|err| {
        Error::RemoteHandshakeApplyError(format!(
            "invalid UTF-8 in compressed SDP handshake payload: {err}"
        ))
    })
}

/// Parse one inbound handshake step frame, bounding raw UTF-8 inputs by `max_raw_bytes`.
fn decode_inbound_frame(payload: &[u8], max_raw_bytes: usize) -> Result<InboundFrame<'_>> {
    match payload {
        [0, b'L', b'Z', b'4', lo, hi, compressed @ ..] => {
            if payload.len() > DEFAULT_MAX_HANDSHAKE_STEP_BYTES {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "LZ4 SDP step of {} bytes exceeds {DEFAULT_MAX_HANDSHAKE_STEP_BYTES}",
                    payload.len()
                )));
            }
            decode_lz4_sdp(*lo, *hi, compressed).map(InboundFrame::CompleteSdp)
        }
        [0, b'S', b'D', b'P', index, total, data @ ..] => {
            if data.is_empty() || data.len() > MAX_CHUNK_DATA_BYTES {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "SDP chunk payload length {} outside 1..={MAX_CHUNK_DATA_BYTES}",
                    data.len()
                )));
            }
            if !(2..=MAX_SDP_CHUNKS).contains(total) || index >= total {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "invalid SDP chunk header {index}/{total}"
                )));
            }
            Ok(InboundFrame::Chunk {
                index: *index,
                total: *total,
                data,
            })
        }
        [0, b'A', b'C', b'K', acked] => {
            if acked.saturating_add(1) >= MAX_SDP_CHUNKS {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "invalid SDP chunk ACK index {acked}"
                )));
            }
            Ok(InboundFrame::Ack(*acked))
        }
        [0, ..] => Err(Error::RemoteHandshakeApplyError(
            "unsupported binary SDP handshake frame".to_string(),
        )),
        raw => {
            if raw.len() > max_raw_bytes {
                return Err(Error::RemoteHandshakeApplyError(format!(
                    "raw SDP handshake payload of {} bytes exceeds {max_raw_bytes}-byte ceiling",
                    raw.len()
                )));
            }
            let text = std::str::from_utf8(raw).map_err(|err| {
                Error::RemoteHandshakeApplyError(format!("invalid UTF-8 SDP payload: {err}"))
            })?;
            Ok(InboundFrame::CompleteSdp(text.to_owned()))
        }
    }
}

/// State machine driving single-step, LZ4, and multi-chunk WebRTC SDP handshakes.
#[cfg(any(test, feature = "native-webrtc", feature = "web-sys-webrtc"))]
mod driver {
    use std::future::Future;
    use std::sync::Mutex;

    use super::*;
    use crate::core::transport::HandshakeStep;
    use crate::sync_utils::lock_recover;

    /// Encode a 5-byte `\0ACK` step acknowledging receipt of chunk `index`.
    fn encode_ack(index: u8) -> Bytes {
        Bytes::copy_from_slice(&[0, b'A', b'C', b'K', index])
    }

    /// Sum-of-products state space for a connection's WebRTC SDP handshake (`|Rep| == |Spec|`).
    #[derive(Debug, Default)]
    enum Phase {
        /// Initial state before any offer or answer step has begun.
        #[default]
        Fresh,
        /// Transient guard state while an async WebRTC offer/answer call is executing.
        InProgress,
        /// Initiator is transmitting remaining chunks of a multi-chunk offer (`next_index >= 1`).
        InitiatorSendingOffer {
            /// Encoded `\0SDP` offer chunks (`2..=3` items).
            chunks: Vec<Bytes>,
            /// Next chunk index to transmit once `Ack(next_index - 1)` arrives.
            next_index: usize,
        },
        /// Initiator has transmitted the complete offer and awaits the responder's answer.
        InitiatorAwaitingAnswer,
        /// Initiator is reassembling a multi-chunk responder answer.
        InitiatorReceivingAnswer {
            /// Accumulated raw UTF-8 bytes from chunks `0..expected_index`.
            buffer: Vec<u8>,
            /// Next expected chunk ordinal (`1..total`).
            expected_index: u8,
            /// Declared total chunk count (`2..=3`).
            total: u8,
        },
        /// Responder is reassembling a multi-chunk initiator offer.
        ResponderReceivingOffer {
            /// Accumulated raw UTF-8 bytes from chunks `0..expected_index`.
            buffer: Vec<u8>,
            /// Next expected chunk ordinal (`1..total`).
            expected_index: u8,
            /// Declared total chunk count (`2..=3`).
            total: u8,
        },
        /// Responder is transmitting remaining chunks of a multi-chunk answer (`next_index >= 1`).
        ResponderSendingAnswer {
            /// Encoded `\0SDP` answer chunks (`2..=3` items).
            chunks: Vec<Bytes>,
            /// Next chunk index to transmit once `Ack(next_index - 1)` arrives.
            next_index: usize,
        },
        /// Offer/answer negotiation has completed.
        Established,
        /// Terminal state entered if a step errors or is cancelled mid-flight.
        Failed,
    }

    /// Action selected synchronously under the state lock before running any async WebRTC effect.
    enum PlannedAction {
        /// Return a synchronous [`HandshakeStep`] immediately without calling WebRTC I/O.
        Immediate(HandshakeStep),
        /// Generate a local offer SDP on the initiator (`step 0`).
        CreateOffer,
        /// Apply a complete remote offer SDP on the responder and generate a local answer SDP.
        AnswerOffer(String),
        /// Apply a complete remote answer SDP on the initiator and finish the handshake.
        AcceptAnswer(String),
    }

    /// RAII guard that transitions [`SdpHandshakeState`] to [`Phase::Failed`] on drop unless committed.
    struct InProgressGuard<'a> {
        /// Mutex holding the connection's handshake [`Phase`].
        state: &'a Mutex<Phase>,
        /// Whether [`Self::commit`] has written the post-effect [`Phase`].
        committed: bool,
    }

    impl<'a> InProgressGuard<'a> {
        /// Arm a failure rollback guard over `state`.
        fn new(state: &'a Mutex<Phase>) -> Self {
            Self {
                state,
                committed: false,
            }
        }

        /// Commit `next_phase` and disarm the failure fallback.
        fn commit(mut self, next_phase: Phase) {
            *lock_recover(self.state) = next_phase;
            self.committed = true;
        }
    }

    impl Drop for InProgressGuard<'_> {
        fn drop(&mut self) {
            if !self.committed {
                *lock_recover(self.state) = Phase::Failed;
            }
        }
    }

    /// Append one `\0SDP` chunk into `buffer`, returning `Ok(Some(reassembled_utf8))` on the final
    /// chunk or `Ok(None)` when further chunks remain.
    fn append_reassembly_chunk(
        mut buffer: Vec<u8>,
        expected_index: u8,
        total: u8,
        frame: InboundFrame<'_>,
    ) -> Result<(Option<String>, Vec<u8>)> {
        let InboundFrame::Chunk {
            index,
            total: got_total,
            data,
        } = frame
        else {
            return Err(Error::RemoteHandshakeApplyError(format!(
                "expected SDP chunk {expected_index}/{total}"
            )));
        };
        if index != expected_index || got_total != total {
            return Err(Error::RemoteHandshakeApplyError(format!(
                "out-of-order SDP chunk {index}/{got_total}, expected {expected_index}/{total}"
            )));
        }
        let next_len = buffer.len().saturating_add(data.len());
        if next_len > MAX_SDP_HANDSHAKE_BYTES {
            return Err(Error::RemoteHandshakeApplyError(format!(
                "reassembled SDP exceeds {MAX_SDP_HANDSHAKE_BYTES}-byte ceiling ({next_len} bytes)"
            )));
        }
        buffer.extend_from_slice(data);
        if index.saturating_add(1) < total {
            return Ok((None, buffer));
        }
        let sdp = String::from_utf8(buffer).map_err(|err| {
            Error::RemoteHandshakeApplyError(format!("invalid UTF-8 in reassembled SDP: {err}"))
        })?;
        Ok((Some(sdp), Vec::new()))
    }

    /// Advance a chunk-sending state upon receiving `frame`, returning `(next_chunk, has_more)`.
    fn take_acked_chunk(
        chunks: &[Bytes],
        next_index: usize,
        frame: &InboundFrame<'_>,
    ) -> Result<(Bytes, bool)> {
        let InboundFrame::Ack(acked) = frame else {
            return Err(Error::RemoteHandshakeApplyError(
                "expected SDP chunk ACK while transmitting multi-chunk SDP".to_string(),
            ));
        };
        if usize::from(*acked).saturating_add(1) != next_index {
            return Err(Error::RemoteHandshakeApplyError(format!(
                "unexpected SDP chunk ACK {acked} while awaiting index {}",
                next_index.saturating_sub(1)
            )));
        }
        let chunk = chunks
            .get(next_index)
            .cloned()
            .ok_or_else(|| Error::LocalHandshakeGenerationError("missing SDP chunk".to_string()))?;
        let has_more = next_index.saturating_add(1) < chunks.len();
        Ok((chunk, has_more))
    }

    /// Shared per-connection SDP handshake coordinator used by both native and browser WebRTC backends.
    #[derive(Debug, Default)]
    pub(crate) struct SdpHandshakeState {
        /// Synchronized finite-state machine tracking single-step or chunked SDP progress.
        phase: Mutex<Phase>,
    }

    impl SdpHandshakeState {
        /// Construct a fresh [`SdpHandshakeState`] in [`Phase::Fresh`].
        pub(crate) fn new() -> Self {
            Self {
                phase: Mutex::new(Phase::Fresh),
            }
        }

        /// Transition synchronously on `inbound` under the mutex and return the [`PlannedAction`].
        fn plan(&self, inbound: Option<&[u8]>) -> Result<PlannedAction> {
            let mut phase = lock_recover(&self.phase);
            let Some(inbound_bytes) = inbound else {
                return match &*phase {
                    Phase::Fresh => {
                        *phase = Phase::InProgress;
                        Ok(PlannedAction::CreateOffer)
                    }
                    _ => Err(Error::LocalHandshakeGenerationError(
                        "unexpected initial handshake step on active WebRTC connection".to_string(),
                    )),
                };
            };

            if matches!(
                *phase,
                Phase::InProgress | Phase::Established | Phase::Failed
            ) {
                return Err(Error::RemoteHandshakeApplyError(
                    "unexpected inbound handshake step on established WebRTC connection"
                        .to_string(),
                ));
            }

            let current = std::mem::replace(&mut *phase, Phase::Failed);
            let frame = decode_inbound_frame(inbound_bytes, MAX_SDP_HANDSHAKE_BYTES)?;
            match current {
                Phase::Fresh => match frame {
                    InboundFrame::CompleteSdp(offer) => {
                        *phase = Phase::InProgress;
                        Ok(PlannedAction::AnswerOffer(offer))
                    }
                    InboundFrame::Chunk {
                        index: 0,
                        total,
                        data,
                    } => {
                        *phase = Phase::ResponderReceivingOffer {
                            buffer: data.to_vec(),
                            expected_index: 1,
                            total,
                        };
                        Ok(PlannedAction::Immediate(HandshakeStep::Send(encode_ack(0))))
                    }
                    InboundFrame::Chunk { index, total, .. } => {
                        Err(Error::RemoteHandshakeApplyError(format!(
                            "initial SDP offer chunk must start at 0, got {index}/{total}"
                        )))
                    }
                    InboundFrame::Ack(_) => Err(Error::RemoteHandshakeApplyError(
                        "unexpected SDP ACK on fresh responder connection".to_string(),
                    )),
                },
                Phase::ResponderReceivingOffer {
                    buffer,
                    expected_index,
                    total,
                } => {
                    let (maybe_offer, next_buf) =
                        append_reassembly_chunk(buffer, expected_index, total, frame)?;
                    if let Some(offer) = maybe_offer {
                        *phase = Phase::InProgress;
                        Ok(PlannedAction::AnswerOffer(offer))
                    } else {
                        *phase = Phase::ResponderReceivingOffer {
                            buffer: next_buf,
                            expected_index: expected_index.saturating_add(1),
                            total,
                        };
                        Ok(PlannedAction::Immediate(HandshakeStep::Send(encode_ack(
                            expected_index,
                        ))))
                    }
                }
                Phase::InitiatorSendingOffer { chunks, next_index } => {
                    let (chunk, has_more) = take_acked_chunk(&chunks, next_index, &frame)?;
                    *phase = if has_more {
                        Phase::InitiatorSendingOffer {
                            chunks,
                            next_index: next_index.saturating_add(1),
                        }
                    } else {
                        Phase::InitiatorAwaitingAnswer
                    };
                    Ok(PlannedAction::Immediate(HandshakeStep::Send(chunk)))
                }
                Phase::InitiatorAwaitingAnswer => match frame {
                    InboundFrame::CompleteSdp(answer) => {
                        *phase = Phase::InProgress;
                        Ok(PlannedAction::AcceptAnswer(answer))
                    }
                    InboundFrame::Chunk {
                        index: 0,
                        total,
                        data,
                    } => {
                        *phase = Phase::InitiatorReceivingAnswer {
                            buffer: data.to_vec(),
                            expected_index: 1,
                            total,
                        };
                        Ok(PlannedAction::Immediate(HandshakeStep::Send(encode_ack(0))))
                    }
                    InboundFrame::Chunk { index, total, .. } => {
                        Err(Error::RemoteHandshakeApplyError(format!(
                            "initial SDP answer chunk must start at 0, got {index}/{total}"
                        )))
                    }
                    InboundFrame::Ack(_) => Err(Error::RemoteHandshakeApplyError(
                        "unexpected SDP ACK while awaiting WebRTC answer".to_string(),
                    )),
                },
                Phase::InitiatorReceivingAnswer {
                    buffer,
                    expected_index,
                    total,
                } => {
                    let (maybe_answer, next_buf) =
                        append_reassembly_chunk(buffer, expected_index, total, frame)?;
                    if let Some(answer) = maybe_answer {
                        *phase = Phase::InProgress;
                        Ok(PlannedAction::AcceptAnswer(answer))
                    } else {
                        *phase = Phase::InitiatorReceivingAnswer {
                            buffer: next_buf,
                            expected_index: expected_index.saturating_add(1),
                            total,
                        };
                        Ok(PlannedAction::Immediate(HandshakeStep::Send(encode_ack(
                            expected_index,
                        ))))
                    }
                }
                Phase::ResponderSendingAnswer { chunks, next_index } => {
                    let (chunk, has_more) = take_acked_chunk(&chunks, next_index, &frame)?;
                    if has_more {
                        *phase = Phase::ResponderSendingAnswer {
                            chunks,
                            next_index: next_index.saturating_add(1),
                        };
                        Ok(PlannedAction::Immediate(HandshakeStep::Send(chunk)))
                    } else {
                        *phase = Phase::Established;
                        Ok(PlannedAction::Immediate(HandshakeStep::SendFinal(chunk)))
                    }
                }
                Phase::InProgress | Phase::Established | Phase::Failed => {
                    Err(Error::RemoteHandshakeApplyError(
                        "unexpected inbound handshake step on established WebRTC connection"
                            .to_string(),
                    ))
                }
            }
        }

        /// Drive one step of the WebRTC SDP handshake, invoking the backend's async SDP closures only
        /// when a complete offer/answer boundary is reached.
        pub(crate) async fn step<CO, COFut, AO, AOFut, AA, AAFut>(
            &self,
            inbound: Option<Bytes>,
            create_offer: CO,
            answer_offer: AO,
            accept_answer: AA,
        ) -> Result<HandshakeStep>
        where
            CO: FnOnce() -> COFut,
            COFut: Future<Output = Result<String>>,
            AO: FnOnce(String) -> AOFut,
            AOFut: Future<Output = Result<String>>,
            AA: FnOnce(String) -> AAFut,
            AAFut: Future<Output = Result<()>>,
        {
            match self.plan(inbound.as_deref())? {
                PlannedAction::Immediate(step) => Ok(step),
                PlannedAction::CreateOffer => {
                    drop(inbound);
                    drop(answer_offer);
                    drop(accept_answer);
                    let guard = InProgressGuard::new(&self.phase);
                    let local_sdp = create_offer().await?;
                    let steps = encode_sdp_steps(&local_sdp)?;
                    let first = steps.first().cloned().ok_or_else(|| {
                        Error::LocalHandshakeGenerationError(
                            "empty encoded SDP step list".to_string(),
                        )
                    })?;
                    if steps.len() == 1 {
                        guard.commit(Phase::InitiatorAwaitingAnswer);
                    } else {
                        guard.commit(Phase::InitiatorSendingOffer {
                            chunks: steps,
                            next_index: 1,
                        });
                    }
                    Ok(HandshakeStep::Send(first))
                }
                PlannedAction::AnswerOffer(offer) => {
                    drop(inbound);
                    drop(create_offer);
                    drop(accept_answer);
                    let guard = InProgressGuard::new(&self.phase);
                    let local_sdp = answer_offer(offer).await?;
                    let steps = encode_sdp_steps(&local_sdp)?;
                    let first = steps.first().cloned().ok_or_else(|| {
                        Error::LocalHandshakeGenerationError(
                            "empty encoded SDP step list".to_string(),
                        )
                    })?;
                    if steps.len() == 1 {
                        guard.commit(Phase::Established);
                        Ok(HandshakeStep::SendFinal(first))
                    } else {
                        guard.commit(Phase::ResponderSendingAnswer {
                            chunks: steps,
                            next_index: 1,
                        });
                        Ok(HandshakeStep::Send(first))
                    }
                }
                PlannedAction::AcceptAnswer(answer) => {
                    drop(inbound);
                    drop(create_offer);
                    drop(answer_offer);
                    let guard = InProgressGuard::new(&self.phase);
                    accept_answer(answer).await?;
                    guard.commit(Phase::Established);
                    Ok(HandshakeStep::Done)
                }
            }
        }
    }
}

#[cfg(any(test, feature = "native-webrtc", feature = "web-sys-webrtc"))]
pub(crate) use driver::SdpHandshakeState;

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::core::transport::HandshakeStep;
    use crate::core::transport::MAX_HANDSHAKE_STEPS;
    use crate::sync_utils::lock_recover;

    fn multi_candidate_sdp(target_min_len: usize) -> String {
        let mut sdp = String::from(
            "v=0\r\n\
             o=- 4928174928174 2 IN IP4 127.0.0.1\r\n\
             s=-\r\n\
             t=0 0\r\n\
             a=group:BUNDLE 0\r\n\
             m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
             c=IN IP4 0.0.0.0\r\n\
             a=ice-ufrag:abcd1234efgh5678\r\n\
             a=ice-pwd:0123456789abcdef0123456789abcdef\r\n\
             a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
             a=setup:actpass\r\n\
             a=mid:0\r\n\
             a=sctp-port:5000\r\n\
             a=max-message-size:65536\r\n",
        );
        let mut port = 50_000u16;
        while sdp.len() < target_min_len {
            sdp.push_str(&format!(
                "a=candidate:{} 1 udp 2122260223 192.168.{}.{} {port} typ host generation 0 network-id 1\r\n",
                port,
                (port / 256) % 255,
                port % 255
            ));
            sdp.push_str(&format!(
                "a=candidate:{} 1 udp 1686052607 203.0.113.{} {} typ srflx raddr 192.168.1.2 rport {port} generation 0\r\n",
                port.saturating_add(1),
                port % 255,
                port.saturating_add(1000)
            ));
            port = port.saturating_add(2);
        }
        assert!(sdp.len() <= MAX_SDP_HANDSHAKE_BYTES);
        sdp
    }

    fn incompressible_sdp(exact_len: usize) -> String {
        let prefix = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=max-message-size:65536\r\na=x:";
        let suffix = "\r\n";
        let body_len = exact_len - prefix.len() - suffix.len();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/!#$%&()*,-.;<=>?@[]^_`{|}~";
        let mut out = String::with_capacity(exact_len);
        out.push_str(prefix);
        for _ in 0..body_len {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            out.push(char::from(alphabet[(z as usize) % alphabet.len()]));
        }
        out.push_str(suffix);
        assert_eq!(out.len(), exact_len);
        out
    }

    async fn drive_pair(offer_sdp: String, answer_sdp: String) -> Result<(String, String, u8)> {
        let initiator = SdpHandshakeState::new();
        let responder = SdpHandshakeState::new();
        let seen_offer = Mutex::new(None);
        let seen_answer = Mutex::new(None);

        let first = initiator
            .step(
                None,
                || async { Ok(offer_sdp.clone()) },
                |_| async { unreachable!() },
                |_| async { unreachable!() },
            )
            .await?;
        let HandshakeStep::Send(mut wire) = first else {
            panic!("initiator step 0 must emit HandshakeStep::Send");
        };
        validate_inbound_sdp_step(0, &wire)?;

        let mut step_index: u8 = 0;
        loop {
            step_index = step_index.checked_add(1).unwrap();
            assert!(
                step_index < MAX_HANDSHAKE_STEPS,
                "exceeded MAX_HANDSHAKE_STEPS ({MAX_HANDSHAKE_STEPS}) at step {step_index}"
            );
            let responder_out = responder
                .step(
                    Some(wire),
                    || async { unreachable!() },
                    |offer| {
                        *lock_recover(&seen_offer) = Some(offer);
                        async { Ok(answer_sdp.clone()) }
                    },
                    |_| async { unreachable!() },
                )
                .await?;
            match responder_out {
                HandshakeStep::Send(reply) => {
                    validate_inbound_sdp_step(step_index, &reply)?;
                    step_index = step_index.checked_add(1).unwrap();
                    assert!(step_index < MAX_HANDSHAKE_STEPS);
                    let init_out = initiator
                        .step(
                            Some(reply),
                            || async { unreachable!() },
                            |_| async { unreachable!() },
                            |_| async { unreachable!() },
                        )
                        .await?;
                    let HandshakeStep::Send(next_wire) = init_out else {
                        panic!("expected initiator continuation Send at step {step_index}");
                    };
                    validate_inbound_sdp_step(step_index, &next_wire)?;
                    wire = next_wire;
                }
                HandshakeStep::SendFinal(final_reply) => {
                    validate_inbound_sdp_step(step_index, &final_reply)?;
                    let done = initiator
                        .step(
                            Some(final_reply),
                            || async { unreachable!() },
                            |_| async { unreachable!() },
                            |ans| {
                                *lock_recover(&seen_answer) = Some(ans);
                                async { Ok(()) }
                            },
                        )
                        .await?;
                    assert_eq!(done, HandshakeStep::Done);
                    let got_offer = lock_recover(&seen_offer).take().unwrap();
                    let got_answer = lock_recover(&seen_answer).take().unwrap();
                    return Ok((got_offer, got_answer, step_index + 1));
                }
                HandshakeStep::Done => panic!("responder must not return Done"),
            }
        }
    }

    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), tokio::test)]
    async fn test_compact_sdp_remains_verbatim_utf8_single_step() {
        let offer = multi_candidate_sdp(900);
        let answer = multi_candidate_sdp(850);
        assert!(offer.len() <= DEFAULT_MAX_HANDSHAKE_STEP_BYTES);
        let encoded = encode_sdp_steps(&offer).unwrap();
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0].as_ref(), offer.as_bytes());
        assert_eq!(decode_sdp_step(&encoded[0]).unwrap(), offer);

        let (got_offer, got_answer, total_steps) =
            drive_pair(offer.clone(), answer.clone()).await.unwrap();
        assert_eq!(got_offer, offer);
        assert_eq!(got_answer, answer);
        assert_eq!(total_steps, 2);
    }

    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), tokio::test)]
    async fn test_multi_candidate_3kib_sdp_compresses_into_two_step_exchange() {
        let offer = multi_candidate_sdp(3_400);
        let answer = multi_candidate_sdp(3_200);
        assert!(offer.len() > DEFAULT_MAX_HANDSHAKE_STEP_BYTES);
        let encoded = encode_sdp_steps(&offer).unwrap();
        assert_eq!(
            encoded.len(),
            1,
            "realistic 3.4 KiB multi-candidate SDP must fit in 1 LZ4 step (got {} B)",
            encoded[0].len()
        );
        assert!(encoded[0].len() <= DEFAULT_MAX_HANDSHAKE_STEP_BYTES);
        assert_eq!(decode_sdp_step(&encoded[0]).unwrap(), offer);

        let (got_offer, got_answer, total_steps) =
            drive_pair(offer.clone(), answer.clone()).await.unwrap();
        assert_eq!(got_offer, offer);
        assert_eq!(got_answer, answer);
        assert_eq!(total_steps, 2);
    }

    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), tokio::test)]
    async fn test_incompressible_4096b_sdp_completes_via_chunked_fallback_within_10_steps() {
        let offer = incompressible_sdp(MAX_SDP_HANDSHAKE_BYTES);
        let answer = incompressible_sdp(MAX_SDP_HANDSHAKE_BYTES);
        let encoded = encode_sdp_steps(&offer).unwrap();
        assert_eq!(encoded.len(), 3);
        for step in &encoded {
            assert!(step.len() <= DEFAULT_MAX_HANDSHAKE_STEP_BYTES);
        }

        let (got_offer, got_answer, total_steps) =
            drive_pair(offer.clone(), answer.clone()).await.unwrap();
        assert_eq!(got_offer, offer);
        assert_eq!(got_answer, answer);
        assert_eq!(total_steps, MAX_HANDSHAKE_STEPS);
    }

    #[cfg_attr(target_family = "wasm", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_family = "wasm"), test)]
    fn test_oversized_and_spoofed_sdp_frames_fail_closed() {
        let too_large = incompressible_sdp(MAX_SDP_HANDSHAKE_BYTES + 1);
        assert!(encode_sdp_steps(&too_large).is_err());

        // Declared raw_len = 5000 (> 4096) rejected before decompression.
        let mut spoofed = vec![0, b'L', b'Z', b'4'];
        spoofed.extend_from_slice(&5_000u16.to_le_bytes());
        spoofed.extend_from_slice(&lz4_flex::block::compress(b"v=0\r\n"));
        assert!(validate_inbound_sdp_step(0, &spoofed).is_err());

        // ACK at step 0 or non-zero chunk index at step 0 rejected before peer-slot allocation.
        assert!(validate_inbound_sdp_step(0, b"\0ACK\x00").is_err());
        assert!(validate_inbound_sdp_step(0, b"\0SDP\x01\x02v=0\r\n").is_err());
    }
}
