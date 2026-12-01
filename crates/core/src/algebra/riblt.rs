#![deny(missing_docs)]

//! Rateless Invertible Bloom Lookup Tables (`RIBLT`, Yang et al., *ACM SIGCOMM 2024*).
//!
//! # Algebraic Model
//!
//! Set reconciliation between two finite sets $A, B \subseteq \mathcal{U}$ is lifted into homomorphic
//! projections from the boolean symmetric-difference group $(2^{\mathcal{U}}, \triangle, \varnothing)$
//! into two target [`AbelianGroup`]s:
//!
//! 1. **Whole-Set Homomorphism ([`SetFingerprint`])**:
//!    $$\operatorname{fp}(S) = \bigoplus_{x \in S} H_{\mathrm{fp}}(x) \in (\mathbb{F}_2)^{256}$$
//!    Satisfies $\operatorname{fp}(A \triangle B) = \operatorname{fp}(A) - \operatorname{fp}(B)$,
//!    providing a `32 B` $O(1)$ zero-difference check when $A = B$ and a $2^{-256}$ completion
//!    witness at the end of peeling.
//! 2. **Rateless Coded Symbol Stream ([`CodedSymbol`])**:
//!    Each item $x \in \mathcal{U}$ deterministically generates a strictly increasing index stream
//!    $0 = i_0(x) < i_1(x) < i_2(x) < \dots$ via 256-bit `xoshiro256++` integer inverse-square-root
//!    sampling ([`RibltMapping`]), achieving asymptotic mapping density
//!    $\Pr[k \in M(x)] \approx (1 + k / 1.5)^{-1}$ with **zero floating-point operations** and
//!    $2^{128}$ birthday collision resistance against stopping-set poisoning.
//!    At index $k$, the coded symbol is the exact group sum
//!    $$c_k(S) = \sum_{x \in S,\, k \in M(x)} \iota(x) \in (\mathbb{Z}/2^{64}\mathbb{Z}) \times (\mathbb{F}_2)^{160} \times (\mathbb{F}_2)^{160} \times (\mathbb{F}_2)^{256} \times (\mathbb{F}_2)^{64}.$$
//!    By group linearity, $c_k(A) - c_k(B)$ cancels every shared element $x \in A \cap B$, leaving
//!    only $A \setminus B$ (`+1`) and $B \setminus A$ (`-1`) in communication $O(|A \triangle B|)$.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::collections::BinaryHeap;
use std::collections::VecDeque;
use std::ops::Add;
use std::ops::Neg;
use std::ops::Sub;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

use crate::algebra::AbelianGroup;
use crate::algebra::Zero;
use crate::dht::entry::Entry;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::error::Error;
use crate::error::Result;

/// Maximum magnitude of [`CodedSymbol::count`] accepted on the wire (`2^30`), bounding adversarial
/// symbol inputs far away from 64-bit modular wraparound.
pub const MAX_RIBLT_SYMBOL_COUNT: u64 = 1 << 30;

/// Maximum cumulative rateless symbols buffered per reconciliation session before falling back
/// to bounded cursor-paged items.
pub const MAX_RIBLT_TOTAL_SYMBOLS: usize = 256;

/// Domain-separation prefix for 256-bit [`SetFingerprint`] item hashes.
const FP_DOMAIN_PREFIX: &[u8] = b"rings-riblt-fp-v1\0";
/// Domain-separation prefix for 64-bit [`CodedSymbol`] singleton purity checksums.
const CHK_DOMAIN_PREFIX: &[u8] = b"rings-riblt-chk-v1\0";
/// Domain-separation prefix for 256-bit `xoshiro256++` [`RibltMapping`] seeds.
const MAP_DOMAIN_PREFIX: &[u8] = b"rings-riblt-map-v1\0";

/// 256-bit `xoshiro256++` PRNG step (Blackman & Vigna), ensuring $2^{128}$ birthday resistance
/// against adversarial stopping-set collisions.
const fn next_xoshiro256pp(s: &mut [u64; 4]) -> u64 {
    let result = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]);
    let t = s[1] << 17;
    s[2] ^= s[0];
    s[3] ^= s[1];
    s[1] ^= s[2];
    s[0] ^= s[3];
    s[2] ^= t;
    s[3] = s[3].rotate_left(45);
    result
}

/// Bitwise XOR of two fixed-size byte arrays.
fn xor_bytes<const N: usize>(left: &[u8; N], right: &[u8; N]) -> [u8; N] {
    std::array::from_fn(|idx| {
        let l = left.get(idx).copied().unwrap_or(0);
        let r = right.get(idx).copied().unwrap_or(0);
        l ^ r
    })
}

/// Extract the big-endian 20-byte representation of a [`Did`].
fn did_bytes(did: Did) -> [u8; 20] {
    let h160: ethereum_types::H160 = did.into();
    h160.to_fixed_bytes()
}

/// Canonical `(key, entry_did, digest)` element reconciled across DHT storage and relay custody.
///
/// Carries both the storage slot `key` and the stored carrier's `entry_did` so an affine
/// placement receiver can distinguish a same-carrier CRDT update (`local.did == incoming.entry_did`)
/// from an un-mergeable affine-coset collision (`local.did != incoming.entry_did`) without
/// pulling the payload.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
pub struct ReconcileItem {
    /// Placement or carrier [`Did`] key.
    pub key: Did,
    /// Carrier [`Entry::did`] stored at `key` (`== key` for `RelayMessage` and primary `Data` home).
    pub entry_did: Did,
    /// Keccak-256 digest of the canonical serialized [`Entry`] state at `key`.
    pub digest: [u8; 32],
}

impl ReconcileItem {
    /// Construct a reconciliation item from an explicit `(key, entry_did, digest)` triple.
    pub const fn new(key: Did, entry_did: Did, digest: [u8; 32]) -> Self {
        Self {
            key,
            entry_did,
            digest,
        }
    }

    /// Construct the canonical reconciliation item of `entry` stored at `key`.
    pub fn of_entry(key: Did, entry: &Entry) -> Result<Self> {
        let wire = rings_codec::serialize(entry).map_err(Error::CodecSerialize)?;
        Ok(Self {
            key,
            entry_did: entry.did,
            digest: keccak256(&wire),
        })
    }

    /// Compute `keccak256(prefix || key_bytes || entry_did_bytes || digest)`.
    fn domain_hash(&self, prefix: &[u8]) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(prefix.len() + 72);
        preimage.extend_from_slice(prefix);
        preimage.extend_from_slice(&did_bytes(self.key));
        preimage.extend_from_slice(&did_bytes(self.entry_did));
        preimage.extend_from_slice(&self.digest);
        keccak256(&preimage)
    }

    /// Domain-separated 64-bit purity checksum for [`CodedSymbol`] singleton verification.
    pub fn checksum(&self) -> u64 {
        let hash = self.domain_hash(CHK_DOMAIN_PREFIX);
        let prefix: [u8; 8] = std::array::from_fn(|idx| hash.get(idx).copied().unwrap_or(0));
        u64::from_le_bytes(prefix)
    }

    /// Domain-separated 256-bit contribution to a [`SetFingerprint`].
    pub fn fingerprint(&self) -> SetFingerprint {
        SetFingerprint(self.domain_hash(FP_DOMAIN_PREFIX))
    }

    /// Derive the non-zero 256-bit `xoshiro256++` initial state for [`RibltMapping`].
    fn mapping_seed(&self) -> [u64; 4] {
        let hash = self.domain_hash(MAP_DOMAIN_PREFIX);
        let mut words = [0_u64; 4];
        for (slot, word) in words.iter_mut().enumerate() {
            let base = slot * 8;
            let bytes: [u8; 8] =
                std::array::from_fn(|off| hash.get(base + off).copied().unwrap_or(0));
            *word = u64::from_le_bytes(bytes);
        }
        if words == [0_u64; 4] {
            words[0] = 1;
        }
        words
    }

    /// Lift this single item into its positive (`+1`) [`CodedSymbol`] generator.
    pub fn to_symbol(&self) -> CodedSymbol {
        CodedSymbol {
            count: 1,
            key_xor: did_bytes(self.key),
            entry_did_xor: did_bytes(self.entry_did),
            digest_xor: self.digest,
            checksum: self.checksum(),
        }
    }
}

/// Homomorphic 256-bit XOR set fingerprint over $(\mathbb{F}_2)^{256}$.
///
/// Law (Homomorphism): `fp(A Δ B) == fp(A) - fp(B)` for all finite sets $A, B$.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
pub struct SetFingerprint(pub [u8; 32]);

impl SetFingerprint {
    /// Compute the canonical set fingerprint of an arbitrary iterator of items (deduplicated first
    /// so duplicate yields do not self-cancel under XOR).
    pub fn of_items(items: impl IntoIterator<Item = ReconcileItem>) -> Self {
        let distinct: BTreeSet<ReconcileItem> = items.into_iter().collect();
        Self::of_distinct(&distinct)
    }

    /// Compute the fingerprint of an already-deduplicated set of items.
    pub fn of_distinct<'a>(items: impl IntoIterator<Item = &'a ReconcileItem>) -> Self {
        items
            .into_iter()
            .fold(Self::zero(), |acc, item| acc + item.fingerprint())
    }
}

impl Zero for SetFingerprint {
    fn zero() -> Self {
        Self([0_u8; 32])
    }

    fn is_zero(&self) -> bool {
        self.0 == [0_u8; 32]
    }
}

impl Add for SetFingerprint {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self(xor_bytes(&self.0, &rhs.0))
    }
}

impl Neg for SetFingerprint {
    type Output = Self;

    fn neg(self) -> Self::Output {
        self
    }
}

impl Sub for SetFingerprint {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        self + (-rhs)
    }
}

impl AbelianGroup for SetFingerprint {}

/// Deterministic, float-free rateless index generator for one [`ReconcileItem`].
///
/// Emits `0` first (ensuring single-item differences peel at index `0` in one symbol), then steps
/// strictly upward via integer inverse-square-root sampling over 256-bit `xoshiro256++`:
/// $$\Delta_i = \max\!\left(1,\; \left\lceil \frac{(2i + 3)(2^{32} - \lfloor\sqrt{r \cdot 2^{32}}\rfloor)}{2\lfloor\sqrt{r \cdot 2^{32}}\rfloor} \right\rceil\right), \quad r \in [1, 2^{32}].$$
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RibltMapping {
    /// Current 256-bit `xoshiro256++` PRNG state.
    prng_state: [u64; 4],
    /// Next symbol index to emit on [`Self::next_symbol_index`].
    next_index: u64,
}

impl RibltMapping {
    /// Initialize the deterministic symbol-index stream for `item`.
    pub fn new(item: &ReconcileItem) -> Self {
        Self {
            prng_state: item.mapping_seed(),
            next_index: 0,
        }
    }

    /// Inspect the next symbol index this item maps to without advancing the cursor.
    pub const fn peek_index(&self) -> u64 {
        self.next_index
    }

    /// Return the current symbol index and advance to the next strictly larger mapped index.
    pub fn next_symbol_index(&mut self) -> u64 {
        let current = self.next_index;
        // Sample `r ∈ [1, 2^32]` and `s = floor(sqrt(r * 2^32)) ∈ [2^16, 2^32]` using pure
        // integer arithmetic so `x86_64`, `aarch64`, and `wasm32` emit bit-identical streams.
        let r = (u128::from(next_xoshiro256pp(&mut self.prng_state) >> 32)).saturating_add(1);
        let s = (r << 32).isqrt().max(1);
        let two_i_plus_3 = u128::from(current).saturating_mul(2).saturating_add(3);
        let numerator = two_i_plus_3.saturating_mul((1_u128 << 32).saturating_sub(s));
        let denominator = s.saturating_mul(2);
        let jump = u64::try_from(numerator.div_ceil(denominator).max(1)).unwrap_or(u64::MAX);
        self.next_index = current.saturating_add(jump);
        current
    }

    /// Purely collect all mapped cell indices in `[from_idx .. end_idx)` and return the advanced
    /// mapping cursor positioned at the first index `>= end_idx`.
    fn collect_indices_in(mut self, from_idx: usize, end_idx: usize) -> (Vec<usize>, Self) {
        let end_u64 = u64::try_from(end_idx).unwrap_or(u64::MAX);
        let mut indices = Vec::new();
        while self.peek_index() < end_u64 {
            if let Ok(cell_idx) = usize::try_from(self.next_symbol_index()) {
                if cell_idx >= from_idx {
                    indices.push(cell_idx);
                }
            }
        }
        (indices, self)
    }
}

/// Sign of a peeled pure [`CodedSymbol`] relative to `(remote_sketch - local_sketch)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeelDirection {
    /// `count == +1`: item belongs to `remote \ local`.
    RemoteOnly,
    /// `count == -1`: item belongs to `local \ remote`.
    LocalOnly,
}

impl PeelDirection {
    /// Additive inverse delta added to every mapped difference cell `remote[k] - local[k]` to
    /// cancel a peeled item:
    /// - [`Self::RemoteOnly`] contributed `+item_symbol`, so cancellation adds `-item_symbol`.
    /// - [`Self::LocalOnly`] contributed `-item_symbol`, so cancellation adds `+item_symbol`.
    fn cancellation_delta(self, item_symbol: CodedSymbol) -> CodedSymbol {
        match self {
            Self::RemoteOnly => -item_symbol,
            Self::LocalOnly => item_symbol,
        }
    }
}

/// Deserialize a [`CodedSymbol::count`] bounded within `[-MAX_RIBLT_SYMBOL_COUNT, MAX_RIBLT_SYMBOL_COUNT]`.
fn deserialize_bounded_count<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where D: Deserializer<'de> {
    let count = i64::deserialize(deserializer)?;
    if count.unsigned_abs() > MAX_RIBLT_SYMBOL_COUNT {
        return Err(serde::de::Error::custom(format!(
            "RIBLT symbol count {count} exceeds bound {MAX_RIBLT_SYMBOL_COUNT}"
        )));
    }
    Ok(count)
}

/// One coded symbol in the rateless RIBLT stream (`74..=92 B` varint-encoded on the wire).
///
/// Group addition uses modular `wrapping_add` / `wrapping_neg` over $\mathbb{Z}/2^{64}\mathbb{Z}$
/// so [`AbelianGroup`] associativity and invertibility hold unconditionally across all `i64`
/// values, while wire deserialization bounds `|count| <= MAX_RIBLT_SYMBOL_COUNT`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodedSymbol {
    /// Signed multiplicity of mapped items in $\mathbb{Z}/2^{64}\mathbb{Z}$.
    #[serde(deserialize_with = "deserialize_bounded_count")]
    count: i64,
    /// XOR sum of 20-byte placement or carrier keys.
    key_xor: [u8; 20],
    /// XOR sum of 20-byte carrier `Entry::did`s.
    entry_did_xor: [u8; 20],
    /// XOR sum of 32-byte item state digests.
    digest_xor: [u8; 32],
    /// XOR sum of 64-bit domain-separated item purity checksums.
    checksum: u64,
}

impl CodedSymbol {
    /// Return the signed multiplicity accumulated in this cell.
    pub const fn count(&self) -> i64 {
        self.count
    }

    /// Semantic predicate: test whether this cell is a pure singleton (`count == ±1` with matching
    /// domain-separated item checksum) and return its recovered `(item, direction)`.
    pub fn pure_item(&self) -> Option<(ReconcileItem, PeelDirection)> {
        let direction = match self.count {
            1 => PeelDirection::RemoteOnly,
            -1 => PeelDirection::LocalOnly,
            _ => return None,
        };
        let key: Did = ethereum_types::H160::from(self.key_xor).into();
        let entry_did: Did = ethereum_types::H160::from(self.entry_did_xor).into();
        let candidate = ReconcileItem::new(key, entry_did, self.digest_xor);
        (candidate.checksum() == self.checksum).then_some((candidate, direction))
    }
}

impl Zero for CodedSymbol {
    fn zero() -> Self {
        Self::default()
    }

    fn is_zero(&self) -> bool {
        self.count == 0
            && self.key_xor == [0_u8; 20]
            && self.entry_did_xor == [0_u8; 20]
            && self.digest_xor == [0_u8; 32]
            && self.checksum == 0
    }
}

impl Add for CodedSymbol {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        let checksum_bytes = xor_bytes(&self.checksum.to_le_bytes(), &rhs.checksum.to_le_bytes());
        Self {
            count: self.count.wrapping_add(rhs.count),
            key_xor: xor_bytes(&self.key_xor, &rhs.key_xor),
            entry_did_xor: xor_bytes(&self.entry_did_xor, &rhs.entry_did_xor),
            digest_xor: xor_bytes(&self.digest_xor, &rhs.digest_xor),
            checksum: u64::from_le_bytes(checksum_bytes),
        }
    }
}

impl Neg for CodedSymbol {
    type Output = Self;

    fn neg(self) -> Self::Output {
        Self {
            count: self.count.wrapping_neg(),
            key_xor: self.key_xor,
            entry_did_xor: self.entry_did_xor,
            digest_xor: self.digest_xor,
            checksum: self.checksum,
        }
    }
}

impl Sub for CodedSymbol {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        self + (-rhs)
    }
}

impl AbelianGroup for CodedSymbol {}

/// Per-item generator slot inside [`RibltEncoder`].
#[derive(Clone, Copy, Debug)]
struct EncoderSlot {
    /// Precomputed `+1` coded symbol generator of this item.
    symbol: CodedSymbol,
    /// Stateful rateless index mapping cursor for this item.
    mapping: RibltMapping,
}

/// Streaming rateless encoder producing [`CodedSymbol`]s in $O(|S| \log K + K)$ heap steps.
#[derive(Clone, Debug)]
pub struct RibltEncoder {
    /// Distinct encoded items and their rateless index generators.
    slots: Vec<EncoderSlot>,
    /// Min-heap ordering `(next_mapped_symbol_index, slot_index)` across `slots`.
    heap: BinaryHeap<Reverse<(u64, usize)>>,
    /// Homomorphic 256-bit fingerprint of the encoded set.
    fingerprint: SetFingerprint,
    /// Sequential symbol index to emit on the next [`Self::next_symbol`] call.
    next_emit_index: u64,
}

impl RibltEncoder {
    /// Construct a canonical rateless encoder over `items` (deduplicated into a set).
    pub fn from_items(items: impl IntoIterator<Item = ReconcileItem>) -> Self {
        let distinct: BTreeSet<ReconcileItem> = items.into_iter().collect();
        let fingerprint = SetFingerprint::of_distinct(&distinct);
        let mut slots = Vec::with_capacity(distinct.len());
        let mut heap = BinaryHeap::with_capacity(distinct.len());
        for (idx, item) in distinct.into_iter().enumerate() {
            let mut mapping = RibltMapping::new(&item);
            let first = mapping.next_symbol_index();
            slots.push(EncoderSlot {
                symbol: item.to_symbol(),
                mapping,
            });
            heap.push(Reverse((first, idx)));
        }
        Self {
            slots,
            heap,
            fingerprint,
            next_emit_index: 0,
        }
    }

    /// Return the 256-bit [`SetFingerprint`] of the encoded set.
    pub const fn fingerprint(&self) -> SetFingerprint {
        self.fingerprint
    }

    /// Number of distinct items in the encoded set.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the encoded set is empty.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Produce the next sequential [`CodedSymbol`] at `next_emit_index` and advance by one.
    pub fn next_symbol(&mut self) -> CodedSymbol {
        let target = self.next_emit_index;
        self.next_emit_index = self.next_emit_index.saturating_add(1);
        let mut acc = CodedSymbol::zero();
        while let Some(&Reverse((mapped_idx, slot_idx))) = self.heap.peek() {
            if mapped_idx > target {
                break;
            }
            let _ = self.heap.pop();
            if let Some(slot) = self.slots.get_mut(slot_idx) {
                if mapped_idx == target {
                    acc = acc + slot.symbol;
                }
                let next_idx = slot.mapping.next_symbol_index();
                self.heap.push(Reverse((next_idx, slot_idx)));
            }
        }
        acc
    }

    /// Advance the stream to `start_index` (if behind) and emit `count` contiguous symbols.
    pub fn produce_window(&mut self, start_index: u32, count: usize) -> Vec<CodedSymbol> {
        let start = u64::from(start_index);
        while self.next_emit_index < start {
            let _ = self.next_symbol();
        }
        (0..count).map(|_| self.next_symbol()).collect()
    }
}

/// Errors returned when ingesting an untrusted RIBLT symbol window.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RibltDecodeError {
    /// Incoming `start_index` did not match the decoder's current symbol frontier.
    #[error("RIBLT window start_index {got} does not match expected frontier {expected}")]
    NonContiguousWindow {
        /// Expected contiguous frontier index.
        expected: u32,
        /// Received `start_index`.
        got: u32,
    },
    /// Total symbols across rounds would exceed [`MAX_RIBLT_TOTAL_SYMBOLS`].
    #[error("RIBLT symbol count {requested} exceeds session cap {MAX_RIBLT_TOTAL_SYMBOLS}")]
    SymbolBudgetExceeded {
        /// Total symbols requested.
        requested: usize,
    },
    /// Peeling encountered a contradictory duplicate or unmapped item from corrupted symbols.
    #[error("RIBLT symbol stream produced inconsistent peel state")]
    InconsistentSymbolStream,
}

/// Result of ingesting a rateless symbol window into [`RibltDecoder`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeOutcome {
    /// All cells peeled to zero and the 256-bit [`SetFingerprint`] witness matched `local Δ remote`.
    Converged,
    /// Peeling stalled cleanly before recovering the full symmetric difference; request more symbols.
    Incomplete {
        /// Cumulative coded symbols ingested so far.
        symbols_ingested: u32,
    },
}

impl DecodeOutcome {
    /// Whether the symmetric difference has been completely and verifiably recovered.
    pub const fn is_converged(self) -> bool {
        matches!(self, Self::Converged)
    }
}

/// Saved index cursor of an already-peeled item so future symbol windows cancel it in $O(1)$ per hit.
#[derive(Clone, Copy, Debug)]
struct PeeledCursor {
    /// Additive inverse delta (`-sym` for `RemoteOnly`, `+sym` for `LocalOnly`) added to mapped cells.
    cancel_delta: CodedSymbol,
    /// Rateless index cursor positioned at the first index `>= cells.len()`.
    mapping: RibltMapping,
}

/// Pure witness produced by [`PeelState::verify_peel`] before any decoder state is mutated.
#[derive(Clone, Debug)]
struct VerifiedPeel {
    /// Recovered item.
    item: ReconcileItem,
    /// Side of the symmetric difference (`RemoteOnly` vs `LocalOnly`).
    direction: PeelDirection,
    /// Additive inverse delta added to every mapped cell in `mapped_indices`.
    cancel_delta: CodedSymbol,
    /// All buffered cell indices in `[0 .. cells.len())` mapped by `item` (guaranteed to contain `idx`).
    mapped_indices: Vec<usize>,
    /// Advanced cursor positioned at the first index `>= cells.len()`.
    next_mapping: RibltMapping,
}

/// Evolving peel state separated from [`RibltDecoder`]'s immutable local symbol basis so window
/// transitions are pure (`&PeelState -> Result<(PeelState, DecodeOutcome)>`) with zero partial
/// mutation on error.
#[derive(Clone, Debug, Default)]
struct PeelState {
    /// Residual difference cells `remote_sym[k] - local_sym[k]` after peeling so far.
    cells: Vec<CodedSymbol>,
    /// Queue of cell indices that currently appear pure and await peeling.
    pure_queue: VecDeque<usize>,
    /// Cursors of already-peeled items used to cancel newly ingested symbol windows.
    peeled_cursors: Vec<PeeledCursor>,
    /// Recovered items belonging to `remote \ local`.
    remote_only: BTreeSet<ReconcileItem>,
    /// Recovered items belonging to `local \ remote`.
    local_only: BTreeSet<ReconcileItem>,
    /// Running XOR sum of fingerprints of all peeled items (`remote_only ∪ local_only`).
    peeled_fingerprint: SetFingerprint,
}

impl PeelState {
    /// Purely validate whether `cells[idx]` holds a genuine, unpeeled singleton mapped to `idx`,
    /// without mutating `self`.
    fn verify_peel(
        &self,
        idx: usize,
    ) -> std::result::Result<Option<VerifiedPeel>, RibltDecodeError> {
        // An earlier cascade in the same batch may have already cancelled `cells[idx]` to zero;
        // skip non-pure cells cleanly.
        let Some((item, direction)) = self.cells.get(idx).and_then(CodedSymbol::pure_item) else {
            return Ok(None);
        };
        // Law (Disjoint symmetric-difference bipartition): every element of `A Δ B` appears at
        // multiplicity 1 on at most one side. Seeing an already-peeled item again witnesses a
        // corrupted or forged symbol stream.
        if self.remote_only.contains(&item) || self.local_only.contains(&item) {
            return Err(RibltDecodeError::InconsistentSymbolStream);
        }
        // Law (Source-cell membership): a genuine singleton peeled from `cells[idx]` must map to
        // `idx` (`idx ∈ M(item)`). Rejects forged pure symbols placed at unmapped indices.
        let (mapped_indices, next_mapping) =
            RibltMapping::new(&item).collect_indices_in(0, self.cells.len());
        if !mapped_indices.contains(&idx) {
            return Err(RibltDecodeError::InconsistentSymbolStream);
        }
        Ok(Some(VerifiedPeel {
            item,
            direction,
            cancel_delta: direction.cancellation_delta(item.to_symbol()),
            mapped_indices,
            next_mapping,
        }))
    }

    /// Infallibly commit a [`VerifiedPeel`] produced by [`Self::verify_peel`].
    fn apply_verified_peel(&mut self, peel: VerifiedPeel) {
        match peel.direction {
            PeelDirection::RemoteOnly => {
                self.remote_only.insert(peel.item);
            }
            PeelDirection::LocalOnly => {
                self.local_only.insert(peel.item);
            }
        }
        self.peeled_fingerprint = self.peeled_fingerprint + peel.item.fingerprint();
        for cell_idx in peel.mapped_indices {
            if let Some(cell) = self.cells.get_mut(cell_idx) {
                *cell = *cell + peel.cancel_delta;
                if cell.pure_item().is_some() {
                    self.pure_queue.push_back(cell_idx);
                }
            }
        }
        self.peeled_cursors.push(PeeledCursor {
            cancel_delta: peel.cancel_delta,
            mapping: peel.next_mapping,
        });
    }

    /// Purely verify whether all residual cells are zero and the 256-bit fingerprint witness
    /// (`peeled_fingerprint == local_fp - remote_fp`) holds.
    fn check_completion(
        &self,
        local_fingerprint: SetFingerprint,
        remote_fingerprint: SetFingerprint,
    ) -> DecodeOutcome {
        let expected_diff_fp = local_fingerprint - remote_fingerprint;
        if self.peeled_fingerprint == expected_diff_fp && self.cells.iter().all(Zero::is_zero) {
            DecodeOutcome::Converged
        } else {
            DecodeOutcome::Incomplete {
                symbols_ingested: u32::try_from(self.cells.len()).unwrap_or(u32::MAX),
            }
        }
    }

    /// Pure window transition `(&PeelState, window) -> Result<(PeelState, DecodeOutcome)>`.
    ///
    /// Never mutates `self`; if peeling detects an inconsistent stream mid-batch, the caller's
    /// prior state remains completely untouched.
    fn step(
        &self,
        local_symbols: &[CodedSymbol],
        local_fingerprint: SetFingerprint,
        start_index: u32,
        remote_symbols: &[CodedSymbol],
        remote_fingerprint: SetFingerprint,
    ) -> std::result::Result<(Self, DecodeOutcome), RibltDecodeError> {
        if self.cells.is_empty() && start_index == 0 && local_fingerprint == remote_fingerprint {
            return Ok((self.clone(), DecodeOutcome::Converged));
        }
        let expected = u32::try_from(self.cells.len()).unwrap_or(u32::MAX);
        if start_index != expected {
            return Err(RibltDecodeError::NonContiguousWindow {
                expected,
                got: start_index,
            });
        }
        let new_total = self.cells.len().saturating_add(remote_symbols.len());
        if new_total > MAX_RIBLT_TOTAL_SYMBOLS {
            return Err(RibltDecodeError::SymbolBudgetExceeded {
                requested: new_total,
            });
        }

        let mut next = self.clone();
        let old_len = next.cells.len();
        for (offset, &remote_sym) in remote_symbols.iter().enumerate() {
            let local_sym = local_symbols
                .get(old_len + offset)
                .copied()
                .unwrap_or_else(CodedSymbol::zero);
            next.cells.push(remote_sym - local_sym);
        }
        for cursor in &mut next.peeled_cursors {
            let (indices, advanced) = cursor.mapping.collect_indices_in(old_len, new_total);
            cursor.mapping = advanced;
            for cell_idx in indices {
                if let Some(cell) = next.cells.get_mut(cell_idx) {
                    *cell = *cell + cursor.cancel_delta;
                }
            }
        }
        for idx in old_len..new_total {
            if next
                .cells
                .get(idx)
                .is_some_and(|cell| cell.pure_item().is_some())
            {
                next.pure_queue.push_back(idx);
            }
        }
        while let Some(idx) = next.pure_queue.pop_front() {
            if let Some(verified) = next.verify_peel(idx)? {
                next.apply_verified_peel(verified);
            }
        }
        let outcome = next.check_completion(local_fingerprint, remote_fingerprint);
        Ok((next, outcome))
    }
}

/// Incremental rateless peeling decoder recovering `remote \ local` and `local \ remote`.
///
/// Precomputes the bounded `MAX_RIBLT_TOTAL_SYMBOLS` (`256`) local coded symbols on construction
/// (`~17.4 KB` immutable basis) and delegates window ingestion to pure `PeelState::step`
/// transitions so failed windows never leave partial state behind.
#[derive(Clone, Debug)]
pub struct RibltDecoder {
    /// Immutable precomputed local coded symbols `[0 .. MAX_RIBLT_TOTAL_SYMBOLS)`.
    local_symbols: Vec<CodedSymbol>,
    /// Immutable homomorphic 256-bit fingerprint of the local set.
    local_fingerprint: SetFingerprint,
    /// Transactional peel state committed only after a window step succeeds.
    state: PeelState,
}

impl RibltDecoder {
    /// Initialize a compact bounded decoder over `local_items`.
    pub fn from_local_items(local_items: impl IntoIterator<Item = ReconcileItem>) -> Self {
        let mut local_encoder = RibltEncoder::from_items(local_items);
        let local_fingerprint = local_encoder.fingerprint();
        let local_symbols = if local_encoder.is_empty() {
            Vec::new()
        } else {
            local_encoder.produce_window(0, MAX_RIBLT_TOTAL_SYMBOLS)
        };
        Self {
            local_symbols,
            local_fingerprint,
            state: PeelState::default(),
        }
    }

    /// Return the 256-bit [`SetFingerprint`] of the local set.
    pub const fn local_fingerprint(&self) -> SetFingerprint {
        self.local_fingerprint
    }

    /// Number of coded symbols ingested into this decoder so far.
    pub fn symbols_ingested(&self) -> u32 {
        u32::try_from(self.state.cells.len()).unwrap_or(u32::MAX)
    }

    /// Items already peeled that belong to `remote \ local`.
    pub const fn remote_only(&self) -> &BTreeSet<ReconcileItem> {
        &self.state.remote_only
    }

    /// Items already peeled that belong to `local \ remote`.
    pub const fn local_only(&self) -> &BTreeSet<ReconcileItem> {
        &self.state.local_only
    }

    /// Ingest the contiguous remote symbol window `[start_index .. start_index + remote_symbols.len())`
    /// atomically: on `Err`, `self` remains unchanged.
    pub fn ingest_window(
        &mut self,
        start_index: u32,
        remote_symbols: &[CodedSymbol],
        remote_fingerprint: SetFingerprint,
    ) -> std::result::Result<DecodeOutcome, RibltDecodeError> {
        let (next_state, outcome) = self.state.step(
            &self.local_symbols,
            self.local_fingerprint,
            start_index,
            remote_symbols,
            remote_fingerprint,
        )?;
        self.state = next_state;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
