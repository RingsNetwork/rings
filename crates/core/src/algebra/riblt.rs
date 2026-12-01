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
//!    $$c_k(S) = \sum_{x \in S,\, k \in M(x)} \iota(x) \in (\mathbb{Z}/2^{64}\mathbb{Z}) \times (\mathbb{F}_2)^{160} \times (\mathbb{F}_2)^{256} \times (\mathbb{F}_2)^{64}.$$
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

/// Canonical `(key, digest)` element reconciled across DHT storage and relay custody.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
pub struct ReconcileItem {
    /// Placement or carrier [`Did`] key.
    pub key: Did,
    /// Keccak-256 digest of the canonical serialized [`Entry`] state at `key`.
    pub digest: [u8; 32],
}

impl ReconcileItem {
    /// Construct a reconciliation item from an explicit `(key, digest)` pair.
    pub const fn new(key: Did, digest: [u8; 32]) -> Self {
        Self { key, digest }
    }

    /// Construct the canonical reconciliation item of `entry` stored at `key`.
    pub fn of_entry(key: Did, entry: &Entry) -> Result<Self> {
        let wire = rings_codec::serialize(entry).map_err(Error::CodecSerialize)?;
        Ok(Self {
            key,
            digest: keccak256(&wire),
        })
    }

    /// Extract the big-endian 20-byte representation of [`Self::key`].
    fn key_bytes(&self) -> [u8; 20] {
        let h160: ethereum_types::H160 = self.key.into();
        h160.to_fixed_bytes()
    }

    /// Compute `keccak256(prefix || key_bytes || digest)`.
    fn domain_hash(&self, prefix: &[u8]) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(prefix.len() + 52);
        preimage.extend_from_slice(prefix);
        preimage.extend_from_slice(&self.key_bytes());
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
            key_xor: self.key_bytes(),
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
        let r = (u128::from(next_xoshiro256pp(&mut self.prng_state) >> 32)).saturating_add(1);
        let s = (r << 32).isqrt().max(1);
        let two_i_plus_3 = u128::from(current).saturating_mul(2).saturating_add(3);
        let numer = two_i_plus_3.saturating_mul((1_u128 << 32).saturating_sub(s));
        let denom = s.saturating_mul(2);
        let jump = u64::try_from(numer.div_ceil(denom).max(1)).unwrap_or(u64::MAX);
        self.next_index = current.saturating_add(jump);
        current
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

/// One coded symbol in the rateless RIBLT stream (`54..=72 B` varint-encoded on the wire).
///
/// Group addition uses modular `wrapping_add` / `wrapping_neg` over $\mathbb{Z}/2^{64}\mathbb{Z}$
/// so [`AbelianGroup`] associativity and invertibility hold unconditionally across all `i64`
/// values, while wire deserialization bounds `|count| <= MAX_RIBLT_SYMBOL_COUNT`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodedSymbol {
    /// Signed multiplicity of mapped items in $\mathbb{Z}/2^{64}\mathbb{Z}$.
    #[serde(deserialize_with = "deserialize_bounded_count")]
    count: i64,
    /// XOR sum of 20-byte item keys.
    key_xor: [u8; 20],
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
        let candidate = ReconcileItem::new(key, self.digest_xor);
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
    /// Positive (`+1`) generator symbol of the peeled item.
    symbol: CodedSymbol,
    /// Sign direction under which the item was peeled.
    direction: PeelDirection,
    /// Rateless index cursor positioned at the first index `>= cells.len()`.
    mapping: RibltMapping,
}

/// Incremental rateless peeling decoder recovering `remote \ local` and `local \ remote`.
///
/// Precomputes the bounded `MAX_RIBLT_TOTAL_SYMBOLS` (`256`) local coded symbols on construction
/// (`~17.4 KB` flat buffer) instead of retaining an $O(|S_{\text{local}}|)$ heap across rounds.
#[derive(Clone, Debug)]
pub struct RibltDecoder {
    /// Precomputed local coded symbols `[0 .. MAX_RIBLT_TOTAL_SYMBOLS)` (empty when local set is empty).
    local_symbols: Vec<CodedSymbol>,
    /// Homomorphic 256-bit fingerprint of the local set.
    local_fingerprint: SetFingerprint,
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
            cells: Vec::new(),
            pure_queue: VecDeque::new(),
            peeled_cursors: Vec::new(),
            remote_only: BTreeSet::new(),
            local_only: BTreeSet::new(),
            peeled_fingerprint: SetFingerprint::zero(),
        }
    }

    /// Return the 256-bit [`SetFingerprint`] of the local set.
    pub const fn local_fingerprint(&self) -> SetFingerprint {
        self.local_fingerprint
    }

    /// Number of coded symbols ingested into this decoder so far.
    pub fn symbols_ingested(&self) -> u32 {
        u32::try_from(self.cells.len()).unwrap_or(u32::MAX)
    }

    /// Items already peeled that belong to `remote \ local`.
    pub const fn remote_only(&self) -> &BTreeSet<ReconcileItem> {
        &self.remote_only
    }

    /// Items already peeled that belong to `local \ remote`.
    pub const fn local_only(&self) -> &BTreeSet<ReconcileItem> {
        &self.local_only
    }

    /// Ingest the contiguous remote symbol window `[start_index .. start_index + remote_symbols.len())`
    /// and peel all cascading pure singletons.
    pub fn ingest_window(
        &mut self,
        start_index: u32,
        remote_symbols: &[CodedSymbol],
        remote_fingerprint: SetFingerprint,
    ) -> std::result::Result<DecodeOutcome, RibltDecodeError> {
        if self.cells.is_empty() && start_index == 0 && self.local_fingerprint == remote_fingerprint
        {
            return Ok(DecodeOutcome::Converged);
        }
        let expected = self.symbols_ingested();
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

        let old_len = self.cells.len();
        for (offset, &remote_sym) in remote_symbols.iter().enumerate() {
            let local_sym = self
                .local_symbols
                .get(old_len + offset)
                .copied()
                .unwrap_or_else(CodedSymbol::zero);
            self.cells.push(remote_sym - local_sym);
        }
        let limit_u64 = u64::try_from(new_total).unwrap_or(u64::MAX);
        for peeled in &mut self.peeled_cursors {
            Self::cancel_peeled_across_range(
                &mut self.cells,
                peeled,
                u64::try_from(old_len).unwrap_or(0),
                limit_u64,
            );
        }
        for idx in old_len..new_total {
            if self
                .cells
                .get(idx)
                .is_some_and(|cell| cell.pure_item().is_some())
            {
                self.pure_queue.push_back(idx);
            }
        }
        self.peel_to_fixpoint()?;
        Ok(self.check_completion(remote_fingerprint))
    }

    /// Subtract an already-peeled item from newly appended cells in `[from_idx .. end_idx)`.
    fn cancel_peeled_across_range(
        cells: &mut [CodedSymbol],
        peeled: &mut PeeledCursor,
        from_idx: u64,
        end_idx: u64,
    ) {
        while peeled.mapping.peek_index() < end_idx {
            let mapped = peeled.mapping.next_symbol_index();
            if mapped < from_idx {
                continue;
            }
            if let Ok(cell_idx) = usize::try_from(mapped) {
                if let Some(cell) = cells.get_mut(cell_idx) {
                    *cell = match peeled.direction {
                        PeelDirection::RemoteOnly => *cell - peeled.symbol,
                        PeelDirection::LocalOnly => *cell + peeled.symbol,
                    };
                }
            }
        }
    }

    /// Drain `pure_queue`, verifying that every peeled item actually maps to its source cell `idx`.
    fn peel_to_fixpoint(&mut self) -> std::result::Result<(), RibltDecodeError> {
        let end_u64 = u64::try_from(self.cells.len()).unwrap_or(u64::MAX);
        while let Some(idx) = self.pure_queue.pop_front() {
            let Some((item, direction)) = self.cells.get(idx).and_then(CodedSymbol::pure_item)
            else {
                continue;
            };
            let inserted = match direction {
                PeelDirection::RemoteOnly => {
                    !self.local_only.contains(&item) && self.remote_only.insert(item)
                }
                PeelDirection::LocalOnly => {
                    !self.remote_only.contains(&item) && self.local_only.insert(item)
                }
            };
            if !inserted {
                return Err(RibltDecodeError::InconsistentSymbolStream);
            }
            self.peeled_fingerprint = self.peeled_fingerprint + item.fingerprint();
            let symbol = item.to_symbol();
            let mut mapping = RibltMapping::new(&item);
            let mut hit_source = false;
            while mapping.peek_index() < end_u64 {
                let mapped = mapping.next_symbol_index();
                if let Ok(cell_idx) = usize::try_from(mapped) {
                    if cell_idx == idx {
                        hit_source = true;
                    }
                    if let Some(cell) = self.cells.get_mut(cell_idx) {
                        *cell = match direction {
                            PeelDirection::RemoteOnly => *cell - symbol,
                            PeelDirection::LocalOnly => *cell + symbol,
                        };
                        if cell.pure_item().is_some() {
                            self.pure_queue.push_back(cell_idx);
                        }
                    }
                }
            }
            if !hit_source {
                return Err(RibltDecodeError::InconsistentSymbolStream);
            }
            self.peeled_cursors.push(PeeledCursor {
                symbol,
                direction,
                mapping,
            });
        }
        Ok(())
    }

    /// Check whether all residual cells are zero and `peeled_fingerprint == local_fp - remote_fp`.
    fn check_completion(&self, remote_fingerprint: SetFingerprint) -> DecodeOutcome {
        let expected_diff_fp = self.local_fingerprint - remote_fingerprint;
        if self.peeled_fingerprint == expected_diff_fp && self.cells.iter().all(Zero::is_zero) {
            DecodeOutcome::Converged
        } else {
            DecodeOutcome::Incomplete {
                symbols_ingested: self.symbols_ingested(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde::Serialize;

    use super::next_xoshiro256pp;
    use super::CodedSymbol;
    use super::DecodeOutcome;
    use super::ReconcileItem;
    use super::RibltDecodeError;
    use super::RibltDecoder;
    use super::RibltEncoder;
    use super::SetFingerprint;
    use super::MAX_RIBLT_SYMBOL_COUNT;
    use super::MAX_RIBLT_TOTAL_SYMBOLS;
    use crate::algebra::assert_abelian_group_laws;
    use crate::algebra::Zero;
    use crate::dht::Did;
    use crate::ecc::keccak256;

    fn make_item(seed: u64) -> ReconcileItem {
        let mut s = [seed | 1, seed.wrapping_add(1), 0x9e37_79b9, 0x7f4a_7c15];
        let h1 = next_xoshiro256pp(&mut s);
        let h2 = next_xoshiro256pp(&mut s);
        let mut did_bytes = [0_u8; 20];
        did_bytes[..8].copy_from_slice(&h1.to_le_bytes());
        did_bytes[8..16].copy_from_slice(&h2.to_le_bytes());
        let did: Did = ethereum_types::H160::from(did_bytes).into();
        let digest = keccak256(&seed.to_le_bytes());
        ReconcileItem::new(did, digest)
    }

    #[test]
    fn test_fingerprint_and_coded_symbol_satisfy_abelian_group_laws_including_extremes() {
        let items: Vec<ReconcileItem> = (1..=6).map(make_item).collect();
        let fps: Vec<SetFingerprint> = std::iter::once(SetFingerprint::zero())
            .chain(items.iter().map(ReconcileItem::fingerprint))
            .collect();
        assert_abelian_group_laws(&fps);

        let extreme = CodedSymbol {
            count: i64::MAX,
            key_xor: [0xff; 20],
            digest_xor: [0xaa; 32],
            checksum: u64::MAX,
        };
        let min_extreme = CodedSymbol {
            count: i64::MIN,
            key_xor: [0x55; 20],
            digest_xor: [0x33; 32],
            checksum: 1,
        };
        let syms: Vec<CodedSymbol> = std::iter::once(CodedSymbol::zero())
            .chain(items.iter().map(ReconcileItem::to_symbol))
            .chain([extreme, min_extreme])
            .collect();
        assert_abelian_group_laws(&syms);
    }

    #[test]
    fn test_peel_rejects_pure_symbol_placed_at_unmapped_index() {
        let item = make_item(77);
        let mut dec = RibltDecoder::from_local_items([]);
        let mut candidate_item = item;
        for s in 1..1000_u64 {
            let probe = make_item(s);
            let mut m = super::RibltMapping::new(&probe);
            let _ = m.next_symbol_index();
            if m.next_symbol_index() > 1 {
                candidate_item = probe;
                break;
            }
        }
        let forged_window = [CodedSymbol::zero(), candidate_item.to_symbol()];
        let res = dec.ingest_window(0, &forged_window, candidate_item.fingerprint());
        assert_eq!(res, Err(RibltDecodeError::InconsistentSymbolStream));
    }

    #[test]
    fn test_identical_large_sets_converge_with_zero_symbols() {
        let shared: Vec<ReconcileItem> = (0..5_000).map(make_item).collect();
        let enc = RibltEncoder::from_items(shared.iter().copied());
        let mut dec = RibltDecoder::from_local_items(shared);
        let outcome = dec
            .ingest_window(0, &[], enc.fingerprint())
            .expect("empty window valid when fingerprints match");
        assert_eq!(outcome, DecodeOutcome::Converged);
        assert!(dec.remote_only().is_empty());
        assert!(dec.local_only().is_empty());
    }

    #[test]
    fn test_single_difference_peels_in_one_symbol() {
        let shared: Vec<ReconcileItem> = (0..2_000).map(make_item).collect();
        let extra = make_item(999_999);
        let mut remote = shared.clone();
        remote.push(extra);

        let mut enc = RibltEncoder::from_items(remote);
        let first_sym = enc.produce_window(0, 1);
        let mut dec = RibltDecoder::from_local_items(shared);
        let outcome = dec
            .ingest_window(0, &first_sym, enc.fingerprint())
            .expect("1-symbol peel must succeed");
        assert_eq!(outcome, DecodeOutcome::Converged);
        assert_eq!(dec.remote_only().len(), 1);
        assert!(dec.remote_only().contains(&extra));
        assert!(dec.local_only().is_empty());
    }

    #[test]
    fn test_rateless_streaming_scales_with_difference_independent_of_base_size() {
        for base_size in [0_u64, 500, 3_000] {
            let shared: Vec<ReconcileItem> = (0..base_size).map(make_item).collect();
            for diff_half in [1_u64, 4, 16, 48] {
                let mut set_a = shared.clone();
                let mut set_b = shared.clone();
                let expected_a_only: BTreeSet<ReconcileItem> = (0..diff_half)
                    .map(|k| make_item(100_000 + base_size * 100 + k))
                    .collect();
                let expected_b_only: BTreeSet<ReconcileItem> = (0..diff_half)
                    .map(|k| make_item(500_000 + base_size * 100 + k))
                    .collect();
                set_a.extend(expected_a_only.iter().copied());
                set_b.extend(expected_b_only.iter().copied());

                let mut enc_a = RibltEncoder::from_items(set_a);
                let mut dec_b = RibltDecoder::from_local_items(set_b);

                let mut cursor = 0_u32;
                let mut batch = 4_usize;
                let mut converged = false;
                while usize::try_from(cursor).unwrap_or(usize::MAX) < MAX_RIBLT_TOTAL_SYMBOLS {
                    let count =
                        batch.min(MAX_RIBLT_TOTAL_SYMBOLS - usize::try_from(cursor).unwrap_or(0));
                    let syms = enc_a.produce_window(cursor, count);
                    let outcome = dec_b
                        .ingest_window(cursor, &syms, enc_a.fingerprint())
                        .expect("rateless window ingest must succeed");
                    cursor = cursor.saturating_add(u32::try_from(count).unwrap_or(0));
                    if outcome.is_converged() {
                        converged = true;
                        break;
                    }
                    batch = (batch * 2).min(64);
                }

                let total_diff = (diff_half * 2) as u32;
                assert!(
                    converged,
                    "failed to converge for base={base_size}, |Δ|={total_diff}"
                );
                assert_eq!(dec_b.remote_only(), &expected_a_only);
                assert_eq!(dec_b.local_only(), &expected_b_only);
                assert!(
                    cursor <= total_diff * 3 + 8,
                    "excessive symbols {cursor} for |Δ|={total_diff} (base={base_size})"
                );
            }
        }
    }

    #[test]
    fn test_wire_deserialization_rejects_out_of_bounds_symbol_count() {
        #[derive(Serialize)]
        struct RawCodedSymbol {
            count: i64,
            key_xor: [u8; 20],
            digest_xor: [u8; 32],
            checksum: u64,
        }

        for bad_count in [i64::MIN, i64::MAX, (MAX_RIBLT_SYMBOL_COUNT as i64) + 1] {
            let raw = rings_codec::serialize(&RawCodedSymbol {
                count: bad_count,
                key_xor: [0; 20],
                digest_xor: [0; 32],
                checksum: 0,
            })
            .expect("raw serialize ok");
            let decoded: std::result::Result<CodedSymbol, _> = rings_codec::deserialize(&raw);
            assert!(decoded.is_err(), "expected rejection for count={bad_count}");
        }
    }
}
