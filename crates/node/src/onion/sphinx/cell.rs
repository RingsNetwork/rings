//! The cell on a loop edge, `cell = χ ‖ y`, as one owned buffer with one parser (#834 D6, Hop
//! line 1; #1404).
//!
//! ```text
//! parse    : {0,1}^* ⇀ OnionCell,   w ↦ (b, w)       b = |w| (F = 0), χ = w[0, |χ|), y = w[|χ|, b)
//! to_bytes : OnionCell -> {0,1}^*,  (b, w) ↦ w
//! to_bytes ∘ parse = id on its domain,   parse ∘ to_bytes = Some
//! ```
//!
//! **Zero copy** (#843). A cell is exactly its `b`-byte buffer. A relay peels `χ_i` into `χ_{i+1}`
//! in place and deciphers the slot in place, so the buffer it received is the buffer it forwards.
//!
//! **Paid peeling** (#834 L9, #843, #1404). [`Charged`] pairs a cell with the affine token of the
//! initial charge admission took for it, and each additional decapsulation attempt against a
//! retained rotation key charges another `u(b)` before decapsulating, so every hybrid KEM
//! decapsulation is paid for with the units of the cell's own class.

use core::fmt;
use std::borrow::Borrow;

use rand::CryptoRng;
use rand::RngCore;
use rings_aez::KeyError;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768SecretKey;
use rings_core::dht::Did;

use super::carry;
use super::carry::OnionCarryValue;
use super::carry::OnionOpenError;
use super::carry::OnionValueTooWide;
use super::class::OnionLoopClass;
use super::header::peel_in_place_with;
use super::header::OnionCompactHeader;
use super::header::OnionHeader;
use super::header::OnionHeaderRoute;
use super::header::OnionKemError;
use super::header::OnionLoopTag;
use super::header::OnionPeelError;
use super::header::ONION_COMPACT_HEADER_BYTES;
use super::header::ONION_HEADER_BYTES;
use super::header::ONION_HEADER_MAC_BYTES;
use super::layer::decode_expiry;
use super::layer::decode_next;
use super::layer::encode_expiry;
use super::layer::encode_next;
use super::layer::OnionApplication;
use super::layer::OnionArguments;
use super::layer::OnionLayer;
use super::layer::OnionLayerApplication;
use super::layer::OnionLayerHead;
use super::layer::ONION_DID_BYTES;
use super::layer::ONION_EXPIRY_BYTES;
use super::seed::OnionCarryKey;
use super::seed::OnionSegmentKeys;
use super::seed::OnionSegmentSeed;
use super::seed::ONION_CARRY_SEED_BYTES;
use crate::onion::circuit::OnionAdmissionCharge;
use crate::onion::circuit::OnionAdmissionLayer;
use crate::onion::circuit::OnionAdmissionRejection;
use crate::onion::circuit::OnionAdmissionState;
use crate::onion::circuit::OnionExpiry;
use crate::onion::signature::OnionShape;

/// `|υ| = |next| + |χ_compact| + |σ| + |x| = 20 + 2,700 + 32 + 8 = 2,760`, the encoded width of a
/// `2`-hop reply block in an `OnionFrame::Credit` frame (#834 D8, #1404).
pub(crate) const ONION_SURB_BYTES: usize =
    ONION_DID_BYTES + ONION_COMPACT_HEADER_BYTES + ONION_CARRY_SEED_BYTES + ONION_EXPIRY_BYTES;

/// `|υ_full| = |next| + |χ| + |σ| + |x| = 20 + 18,580 + 32 + 8 = 18,640`, the logical byte
/// footprint of a full peeled reply block created at a symbol hop.
pub(crate) const ONION_FULL_SURB_BYTES: usize =
    ONION_DID_BYTES + ONION_HEADER_BYTES + ONION_CARRY_SEED_BYTES + ONION_EXPIRY_BYTES;

// At `KiB32` (`C₀ - 1 = 14,171` B), a `Credit` frame holds `floor(14,166 / 2,760) = 5` SURBs.
const _: () = assert!(ONION_SURB_BYTES == 2760);
const _: () = assert!(ONION_FULL_SURB_BYTES == 18_640);

/// One cell `(b, w)` of a loop edge, `w = χ ‖ y`.
pub(crate) struct OnionCell {
    /// `b`, the observed or chosen cell length.
    class: OnionLoopClass,
    /// `w = χ ‖ y`, exactly `b` bytes.
    bytes: Vec<u8>,
}

/// A value together with the affine token of the one admission charge taken for it.
pub(crate) struct Charged<C> {
    /// The charged value: a cell, then its peeled form.
    value: C,
    /// The token of its charge.
    charge: OnionAdmissionCharge,
}

/// A cell whose header this hop has peeled: `λ_i`, and the buffer now holding `χ_{i+1} ‖ y_{i-1}`.
pub(crate) struct OnionPeeledCell {
    /// `b`, the class of the received cell and of the cell this hop forwards.
    class: OnionLoopClass,
    /// `λ_i`.
    layer: OnionLayer,
    /// `χ_{i+1} ‖ y_{i-1}`: the received buffer, with the next header already in place.
    bytes: Vec<u8>,
}

/// A peeled cell whose layer admission has admitted (epoch, window, replay): the only value with
/// a carry step.
pub(crate) struct OnionAdmittedCell(OnionPeeledCell);

/// The outcome of a hop's carry step, chosen by its layer's application.
#[derive(Debug)]
pub(crate) enum OnionStep {
    /// A relay removed one AEZ layer: the cell it forwards.
    Relayed {
        /// `next_i`, where the cell goes.
        next: Did,
        /// The forwarded cell, of the received class, in the received buffer.
        cell: OnionCell,
    },
    /// A symbol hop received its input: the application, its value and the reply block of its
    /// output.
    Consumed {
        /// `f_i in Σ_I + Σ_W`.
        symbol: OnionShape,
        /// `ā_i`.
        arguments: OnionArguments,
        /// `v`, a view into the received buffer, zeroized on drop.
        value: OnionCarryValue,
        /// The reply block `υ = (next, χ_{i+1}, σ_out, x)` that produces the forwarded cell.
        surb: Box<OnionSurb>,
    },
}

/// Header representation inside an [`OnionSurb`]: either a full `14`-slot header peeled at a
/// symbol hop or a `2`-hop compact `Credit` header expanded on spend.
#[derive(Debug)]
enum SurbHeader {
    /// Full `18,580`-byte header peeled from an inbound cell at `h_k`.
    Full(OnionHeader),
    /// Compact `2,700`-byte `2`-hop header received via `OnionFrame::Credit`.
    Compact(Box<OnionCompactHeader>),
}

impl SurbHeader {
    /// Write the `18,580`-byte [`OnionHeader`] wire layout into `bytes`.
    fn write_header_into(&self, bytes: &mut Vec<u8>) {
        match self {
            Self::Full(header) => header.encode_into(bytes),
            Self::Compact(compact) => compact.expand_header_into(bytes),
        }
    }
}

/// A single-use reply block `υ = (next, χ_υ, σ_υ, x_υ)` (#834 D8) pooled or spent at a symbol hop.
///
/// Affine: no `Clone`, so a reply block is spent at most once; a value too wide for its class
/// hands it back unspent.
pub(crate) struct OnionSurb {
    /// `b`, the class of the cell it produces.
    class: OnionLoopClass,
    /// `next`, the DID the produced cell goes to.
    next: Did,
    /// Full or compact KEM-Sphinx header `χ_υ`.
    header: SurbHeader,
    /// `σ_υ`, zeroized on drop.
    outbound: OnionSegmentSeed,
    /// `x_υ`.
    expiry: OnionExpiry,
}

/// A `2`-hop compact reply block carried on the wire inside `OnionFrame::Credit` (`2,760` bytes).
///
/// Tightness: separates wire-encodable `2`-hop `Credit` SURBs from arbitrary-length `Consumed`
/// [`OnionSurb`]s so `encode_into` is total and canonical (`decode ∘ encode = Some`,
/// `encode ∘ decode = id`).
pub(crate) struct OnionCreditSurb {
    /// `b`, the class of the carrying session loop.
    class: OnionLoopClass,
    /// `next`, the first relay `r_{1,1}` of the return path.
    next: Did,
    /// Compact `2`-hop KEM-Sphinx header (`2,700` bytes).
    header: Box<OnionCompactHeader>,
    /// `σ_υ`, zeroized on drop.
    outbound: OnionSegmentSeed,
    /// `x_υ`.
    expiry: OnionExpiry,
}

// Both `OnionSurb` and `OnionCreditSurb` box their header buffers, staying tiny on the stack.
const _: () = assert!(size_of::<OnionSurb>() <= 256);
const _: () = assert!(size_of::<OnionCreditSurb>() <= 256);

/// A byte string whose length is no loop class: no cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0} bytes is not the length of any onion loop class")]
pub(crate) struct OnionCellWidth(pub(crate) usize);

/// Why a reply block did not produce its cell.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OnionProduceError {
    /// A key of `σ_out`'s segment is weak: the reply block is unusable and is dropped.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The value does not fit the class; the reply block comes back unspent.
    #[error("{width}")]
    ValueTooWide {
        /// The unspent reply block.
        surb: Box<OnionSurb>,
        /// `|v'|` against the class capacity.
        width: OnionValueTooWide,
    },
}

/// Why a hop's carry step failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum OnionStepError {
    /// A key named by the layer's seeds is weak.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// A symbol hop rejected its input slot.
    #[error(transparent)]
    Open(#[from] OnionOpenError),
    /// The cell is narrower than a header.
    #[error("onion cell narrower than its header")]
    Width,
}

/// Why the client did not build a loop's first cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum OnionClientError {
    /// KEM encapsulation failed.
    #[error(transparent)]
    Kem(#[from] OnionKemError),
    /// The value does not fit the class.
    #[error(transparent)]
    ValueTooWide(#[from] OnionValueTooWide),
}

impl OnionCell {
    /// `w ↦ (b, w)` with `b = |w|`: the one parser of a received cell.
    pub(crate) fn parse(payload: &[u8]) -> Result<Self, OnionCellWidth> {
        let class = Self::class_of(payload.len())?;
        Ok(Self {
            class,
            bytes: payload.to_vec(),
        })
    }

    /// The width judge: the class whose cell length is `width`.
    fn class_of(width: usize) -> Result<OnionLoopClass, OnionCellWidth> {
        OnionLoopClass::from_cell_bytes(width).ok_or(OnionCellWidth(width))
    }

    /// `w = χ ‖ y`, exactly `b` bytes: the cell's own buffer.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Return the class `b`.
    pub(crate) const fn class(&self) -> OnionLoopClass {
        self.class
    }

    /// Seal `value` under `keys` after writing `18,580` header bytes via `write_header`.
    fn seal_with_header(
        class: OnionLoopClass,
        write_header: impl FnOnce(&mut Vec<u8>),
        keys: &OnionSegmentKeys,
        value: &[u8],
    ) -> Result<Self, OnionValueTooWide> {
        let mut bytes = Vec::with_capacity(class.cell_bytes());
        write_header(&mut bytes);
        bytes.resize(class.cell_bytes(), 0);
        let slot = bytes.get_mut(ONION_HEADER_BYTES..).unwrap_or_default();
        carry::seal(class, keys, value, slot)?;
        Ok(Self { class, bytes })
    }

    /// The client's first cell of a loop: the header over `route` and `v` sealed for segment 0
    /// under `keys`, in `class`; returns `(cell, t_⋄)`.
    pub(crate) fn client(
        route: &OnionHeaderRoute,
        class: OnionLoopClass,
        keys: &OnionSegmentKeys,
        value: &[u8],
        rng: &mut (impl CryptoRng + RngCore),
    ) -> Result<(Self, OnionLoopTag), OnionClientError> {
        let (header, tag) = OnionHeader::build(route, class, rng)?;
        let cell = Self::seal_with_header(class, |buf| header.encode_into(buf), keys, value)?;
        Ok((cell, tag))
    }

    /// The client tag `t_⋄` of a cell arriving at the client, position `H + 1`: the `γ` field.
    pub(crate) fn loop_tag(&self) -> OnionLoopTag {
        let mut tag = [0_u8; ONION_HEADER_MAC_BYTES];
        tag.iter_mut()
            .zip(
                self.bytes
                    .get(ONION_HEADER_BYTES - ONION_HEADER_MAC_BYTES..ONION_HEADER_BYTES)
                    .unwrap_or_default(),
            )
            .for_each(|(slot, byte)| *slot = *byte);
        OnionLoopTag::new(tag)
    }

    /// The client's view of a returning cell: the last segment's value under `k_{c_n}`, opened in place.
    pub(crate) fn open(self, key: &OnionCarryKey) -> Result<OnionCarryValue, OnionOpenError> {
        let end = self.bytes.len();
        carry::open(key, self.bytes, ONION_HEADER_BYTES..end)
    }

    /// Peel `χ_i` in place under the hop's hybrid KEM keys, calling `authorize_retry` before
    /// each decapsulation attempt beyond the first key.
    fn peel_with_charge<K, F>(
        mut self,
        keys: &[K],
        authorize_retry: F,
    ) -> Result<OnionPeeledCell, OnionPeelError>
    where
        K: Borrow<Secp256k1MlKem768SecretKey>,
        F: FnMut() -> bool,
    {
        let header = self
            .bytes
            .first_chunk_mut::<ONION_HEADER_BYTES>()
            .ok_or(OnionPeelError::Invalid)?;
        let layer = peel_in_place_with(header, self.class, keys, authorize_retry)?;
        Ok(OnionPeeledCell {
            class: self.class,
            layer,
            bytes: self.bytes,
        })
    }
}

impl fmt::Debug for OnionCell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OnionCell")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

impl<C> Charged<C> {
    /// Pair `value` with the token of its charge.
    pub(in crate::onion) const fn new(value: C, charge: OnionAdmissionCharge) -> Self {
        Self { value, charge }
    }

    /// The charged value.
    pub(crate) const fn value(&self) -> &C {
        &self.value
    }
}

impl Charged<OnionCell> {
    /// Settle the charge without peeling when `γ` matches one of the client's own loop tags.
    pub(crate) fn settle(self) -> OnionCell {
        self.value
    }

    /// Peel the charged cell's header under the hop's hybrid KEM keys (`current` followed by
    /// unexpired `retained` keys), calling `authorize_retry` before each additional decapsulation
    /// attempt beyond the first key.
    pub(crate) fn peel_with_charge<K, F>(
        self,
        keys: &[K],
        mut authorize_retry: F,
    ) -> Result<Charged<OnionPeeledCell>, OnionPeelError>
    where
        K: Borrow<Secp256k1MlKem768SecretKey>,
        F: FnMut(OnionLoopClass) -> bool,
    {
        let Self { value, charge } = self;
        let class = value.class();
        value
            .peel_with_charge(keys, || authorize_retry(class))
            .map(|peeled| Charged::new(peeled, charge))
    }

    /// Peel the charged cell's header in tests without additional retry charging.
    #[cfg(test)]
    pub(crate) fn peel<K: Borrow<Secp256k1MlKem768SecretKey>>(
        self,
        keys: &[K],
    ) -> Result<Charged<OnionPeeledCell>, OnionPeelError> {
        self.peel_with_charge(keys, |_| true)
    }
}

impl OnionPeeledCell {
    /// Return the decrypted layer head before admission.
    pub(crate) const fn head(&self) -> &OnionLayerHead {
        &self.layer.head
    }
}

impl Charged<OnionPeeledCell> {
    /// Admit the peeled layer with the token of its own cell: epoch, window, and replay (#834 L9).
    pub(crate) fn admit(
        self,
        admission: &mut OnionAdmissionState,
        now_ms: u128,
    ) -> Result<OnionAdmittedCell, OnionAdmissionRejection> {
        let Self { value, charge } = self;
        let head = &value.layer.head;
        admission.admit(now_ms, charge, OnionAdmissionLayer {
            epoch: head.epoch,
            expiry: head.expiry,
            tag: head.nonce,
        })?;
        Ok(OnionAdmittedCell(value))
    }
}

impl OnionAdmittedCell {
    /// Return the head of `λ_i`, for test assertions on admitted cells.
    #[cfg(test)]
    pub(crate) const fn head(&self) -> &OnionLayerHead {
        &self.0.layer.head
    }

    /// The whole decrypted `λ_i`, head and seeds, for the non-interference law.
    #[cfg(test)]
    pub(crate) const fn layer(&self) -> &OnionLayer {
        &self.0.layer
    }

    /// The carry step of this position, by `λ_i`'s application.
    pub(crate) fn step(self) -> Result<OnionStep, OnionStepError> {
        let OnionPeeledCell {
            class,
            layer,
            mut bytes,
        } = self.0;
        let OnionLayer {
            head,
            inbound,
            outbound,
        } = layer;
        let key = inbound.key()?;
        match head.application {
            OnionLayerApplication::Relay => {
                carry::peel(
                    &key,
                    bytes.get_mut(ONION_HEADER_BYTES..).unwrap_or_default(),
                );
                Ok(OnionStep::Relayed {
                    next: head.next,
                    cell: OnionCell { class, bytes },
                })
            }
            OnionLayerApplication::Apply(OnionApplication { symbol, arguments }) => {
                let header = bytes
                    .first_chunk::<ONION_HEADER_BYTES>()
                    .map(OnionHeader::of)
                    .ok_or(OnionStepError::Width)?;
                let surb = Box::new(OnionSurb {
                    class,
                    next: head.next,
                    header: SurbHeader::Full(header),
                    outbound,
                    expiry: head.expiry,
                });
                let end = bytes.len();
                let value = carry::open(&key, bytes, ONION_HEADER_BYTES..end)?;
                Ok(OnionStep::Consumed {
                    symbol,
                    arguments,
                    value,
                    surb,
                })
            }
        }
    }
}

impl From<OnionCreditSurb> for OnionSurb {
    fn from(credit: OnionCreditSurb) -> Self {
        Self {
            class: credit.class,
            next: credit.next,
            header: SurbHeader::Compact(credit.header),
            outbound: credit.outbound,
            expiry: credit.expiry,
        }
    }
}

impl OnionSurb {
    /// `x_υ`: the pool drops the block at `x_υ` and spends the least `x` first (D8).
    pub(crate) const fn expiry(&self) -> OnionExpiry {
        self.expiry
    }

    /// Return the class `b` of the cell it produces.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(crate) const fn class(&self) -> OnionLoopClass {
        self.class
    }

    /// `next_υ`, the first hop of the reply block's return path.
    pub(crate) const fn next(&self) -> Did {
        self.next
    }

    /// Logical byte footprint of this reply block (`18,640` B for a full peeled header, `2,760` B
    /// for a compact `Credit` reply block), used to enforce SURB pool memory budgets.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(crate) const fn footprint_bytes(&self) -> usize {
        match self.header {
            SurbHeader::Full(_) => ONION_FULL_SURB_BYTES,
            SurbHeader::Compact(_) => ONION_SURB_BYTES,
        }
    }

    /// Construct a synthetic full-header reply block for SURB pool byte-budget unit tests.
    #[cfg(test)]
    pub(crate) fn full_for_test(class: OnionLoopClass, next: Did, expiry: OnionExpiry) -> Self {
        Self {
            class,
            next,
            header: SurbHeader::Full(OnionHeader::of(&[0x5a; ONION_HEADER_BYTES])),
            outbound: OnionSegmentSeed::new([0x33; ONION_CARRY_SEED_BYTES]),
            expiry,
        }
    }

    /// `σ_υ`, for the seed law.
    #[cfg(test)]
    pub(crate) const fn outbound(&self) -> &OnionSegmentSeed {
        &self.outbound
    }

    /// The widest value this reply block can carry, `C₀ - 1` of its class.
    #[cfg(test)]
    pub(crate) const fn capacity(&self) -> usize {
        self.class.value_capacity()
    }

    /// Spend the reply block: `v'` sealed under the segment keys of `σ_υ`, as a cell of its class.
    pub(crate) fn produce(self, value: &[u8]) -> Result<(Did, OnionCell), OnionProduceError> {
        let keys = self.outbound.keys()?;
        match OnionCell::seal_with_header(
            self.class,
            |buf| self.header.write_header_into(buf),
            &keys,
            value,
        ) {
            Ok(cell) => Ok((self.next, cell)),
            Err(width) => Err(OnionProduceError::ValueTooWide {
                surb: Box::new(self),
                width,
            }),
        }
    }
}

impl fmt::Debug for OnionSurb {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OnionSurb")
            .field("class", &self.class)
            .field("next", &self.next)
            .field("expiry", &self.expiry)
            .finish_non_exhaustive()
    }
}

impl OnionCreditSurb {
    /// Construct a wire-encodable `2`-hop `Credit` reply block (#834 D8, #1404).
    pub(crate) fn new(
        class: OnionLoopClass,
        next: Did,
        header: OnionCompactHeader,
        outbound: OnionSegmentSeed,
        expiry: OnionExpiry,
    ) -> Self {
        Self {
            class,
            next,
            header: Box::new(header),
            outbound,
            expiry,
        }
    }

    /// `next_υ`, the first relay of this compact credit reply block's return path.
    #[cfg(any(test, not(rings_native), feature = "exit"))]
    pub(crate) const fn next(&self) -> Did {
        self.next
    }

    /// Encode `next (20 B) ‖ χ_compact (2,700 B) ‖ σ_υ (32 B) ‖ x_υ (8 B)` (`2,760` bytes) into `bytes`.
    pub(crate) fn encode_into(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&encode_next(self.next));
        self.header.encode_into(bytes);
        bytes.extend_from_slice(self.outbound.as_bytes());
        bytes.extend_from_slice(&encode_expiry(self.expiry));
    }

    /// Decode a `2,760`-byte `Credit` reply block for `class`, rejecting off-grid expiries and
    /// the zero/default DID as `next`.
    pub(crate) fn decode(class: OnionLoopClass, bytes: &[u8]) -> Option<Self> {
        let (next, rest) = bytes.split_first_chunk::<ONION_DID_BYTES>()?;
        let next = decode_next(*next);
        if next == Did::default() {
            return None;
        }
        let (header, rest) = rest.split_first_chunk::<ONION_COMPACT_HEADER_BYTES>()?;
        let (outbound, rest) = rest.split_first_chunk::<ONION_CARRY_SEED_BYTES>()?;
        let expiry = <[u8; ONION_EXPIRY_BYTES]>::try_from(rest).ok()?;
        Some(Self {
            class,
            next,
            header: Box::new(OnionCompactHeader::of(header)),
            outbound: OnionSegmentSeed::new(*outbound),
            expiry: decode_expiry(expiry)?,
        })
    }

    /// Spend this credit reply block directly into `(next, OnionCell)`.
    #[cfg(test)]
    pub(crate) fn produce(self, value: &[u8]) -> Result<(Did, OnionCell), OnionProduceError> {
        OnionSurb::from(self).produce(value)
    }
}

impl fmt::Debug for OnionCreditSurb {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OnionCreditSurb")
            .field("class", &self.class)
            .field("next", &self.next)
            .field("expiry", &self.expiry)
            .finish_non_exhaustive()
    }
}
