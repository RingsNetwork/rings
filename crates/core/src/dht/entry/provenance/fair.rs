//! Fair per-writer element materialization and proven-first water-filling retention (#1179, #1220).

use std::cmp::Reverse;
use std::collections::BTreeMap;

use bytes::Bytes;

use super::DataProofKey;
use super::SignedDataMutation;
use crate::consts::MAX_CO_DOTS_PER_ELEMENT;
use crate::dht::entry::crdt::insert_max;
use crate::dht::entry::ElementDigest;
use crate::dht::entry::EntryDot;
use crate::dht::entry::EntryTombstone;
use crate::dht::entry::EntryVersion;
use crate::dht::Did;
use crate::ecc::keccak256;

/// One element attribution candidate `(value, dot, proven)` considered during water-filling.
struct RankedAttribution {
    /// Whether `(value, dot)` carries a verified [`SignedDataMutation`] add proof.
    proven: bool,
    /// Per-writer recency rank (`0` = newest item of this writer in its provenance tier).
    actor_rank: usize,
    /// Payload bytes of the element.
    value: Bytes,
    /// Author dot of this attribution.
    dot: EntryDot,
}

/// Cap sorted ascending secondary co-dots `extra_dots` to the greatest
/// [`MAX_CO_DOTS_PER_ELEMENT`] entries (`top_K` in [`EntryDot`] order).
fn cap_extra_co_dots(extra_dots: &mut Vec<EntryDot>) {
    if extra_dots.len() > MAX_CO_DOTS_PER_ELEMENT {
        let drop_count = extra_dots.len().saturating_sub(MAX_CO_DOTS_PER_ELEMENT);
        extra_dots.drain(..drop_count);
    }
}

/// Check whether `proofs` holds a matching [`SignedDataMutation`] add proof for `(digest, dot)`.
fn is_proven_add(
    proofs: &BTreeMap<DataProofKey, SignedDataMutation>,
    digest: ElementDigest,
    dot: EntryDot,
) -> bool {
    let actor = dot.version.actor;
    !actor.is_default()
        && proofs
            .get(&DataProofKey::Add(digest, actor))
            .is_some_and(|proof| proof.matches_add(digest, dot))
}

/// Materialize normalized data-topic elements under the fair per-writer cap `max_len`,
/// returning `(data, dots, co_dots)` (#1179, #1220).
///
/// Eviction ([`retain_fair_data_elements`]) triggers only when unique `Bytes` values exceed
/// `max_len`, ranking cryptographically proven writers strictly ahead of any unproven attributions
/// as defense in depth while bounding secondary co-dots per element by [`MAX_CO_DOTS_PER_ELEMENT`].
pub(in crate::dht::entry) fn materialize_data_elements(
    values: BTreeMap<Bytes, EntryDot>,
    mut co_values: BTreeMap<Bytes, BTreeMap<Did, EntryDot>>,
    proofs: &BTreeMap<DataProofKey, SignedDataMutation>,
    max_len: usize,
) -> (Vec<Bytes>, Vec<EntryDot>, Vec<(u32, EntryDot)>) {
    if max_len == 0 {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    if values.len() <= max_len {
        let mut visible = values.into_iter().collect::<Vec<_>>();
        visible.sort_by(|(left_value, left_dot), (right_value, right_dot)| {
            left_dot
                .cmp(right_dot)
                .then_with(|| left_value.cmp(right_value))
        });
        let mut data = Vec::with_capacity(visible.len());
        let mut dots = Vec::with_capacity(visible.len());
        let mut co_dots = Vec::new();
        for (index, (value, primary_dot)) in visible.into_iter().enumerate() {
            if let Some(actors) = co_values.remove(&value) {
                if let Ok(index_u32) = u32::try_from(index) {
                    let mut extra_dots = actors
                        .into_values()
                        .filter(|&dot| dot != primary_dot)
                        .collect::<Vec<_>>();
                    extra_dots.sort();
                    cap_extra_co_dots(&mut extra_dots);
                    co_dots.extend(extra_dots.into_iter().map(|dot| (index_u32, dot)));
                }
            }
            data.push(value);
            dots.push(primary_dot);
        }
        return (data, dots, co_dots);
    }

    let check_proofs = !proofs.is_empty();
    let mut attributions: Vec<(Bytes, EntryDot, bool)> = Vec::with_capacity(values.len());
    for (value, primary_dot) in values {
        let digest = check_proofs.then(|| ElementDigest(keccak256(value.as_ref())));
        let proven_of = |dot: EntryDot| digest.is_some_and(|d| is_proven_add(proofs, d, dot));
        match co_values.remove(&value) {
            Some(actors) if !actors.is_empty() => {
                if !primary_dot.is_attributed() {
                    attributions.push((value.clone(), primary_dot, false));
                }
                attributions.extend(
                    actors
                        .into_values()
                        .map(|dot| (value.clone(), dot, proven_of(dot))),
                );
            }
            _ => {
                let proven = proven_of(primary_dot);
                attributions.push((value, primary_dot, proven));
            }
        }
    }
    attributions.sort_by(|(left_value, left_dot, _), (right_value, right_dot, _)| {
        left_dot
            .cmp(right_dot)
            .then_with(|| left_value.cmp(right_value))
    });
    let by_value = retain_fair_data_elements(attributions, max_len);
    let mut primary = by_value
        .into_iter()
        .filter_map(|(value, mut actor_dots)| {
            actor_dots.sort();
            actor_dots.pop().map(|primary_dot| {
                cap_extra_co_dots(&mut actor_dots);
                (value, primary_dot, actor_dots)
            })
        })
        .collect::<Vec<_>>();
    primary.sort_by(|(left_value, left_dot, _), (right_value, right_dot, _)| {
        left_dot
            .cmp(right_dot)
            .then_with(|| left_value.cmp(right_value))
    });
    let mut data = Vec::with_capacity(primary.len());
    let mut dots = Vec::with_capacity(primary.len());
    let mut co_dots = Vec::new();
    for (index, (value, primary_dot, extra_dots)) in primary.into_iter().enumerate() {
        if let Ok(index_u32) = u32::try_from(index) {
            co_dots.extend(extra_dots.into_iter().map(|dot| (index_u32, dot)));
        }
        data.push(value);
        dots.push(primary_dot);
    }
    (data, dots, co_dots)
}

/// Retain up to `max_len` unique `Bytes` values from `visible` (already sorted ascending by
/// `(dot, value)`), placing all cryptographically proven attributions strictly ahead of unproven
/// attributions and bounding each writer within its tier by water-filling recency rank.
pub(in crate::dht::entry) fn retain_fair_data_elements(
    visible: Vec<(Bytes, EntryDot, bool)>,
    max_len: usize,
) -> BTreeMap<Bytes, Vec<EntryDot>> {
    let total = visible.len();
    let (_, mut ranked) = visible.into_iter().rev().fold(
        (
            BTreeMap::<(bool, Did), usize>::new(),
            Vec::with_capacity(total),
        ),
        |(mut seen_per_actor, mut ranked), (value, dot, proven)| {
            let actor_rank = dot.attributed_actor().map_or(usize::MAX, |actor| {
                let count = seen_per_actor.entry((proven, actor)).or_insert(0);
                std::mem::replace(count, count.saturating_add(1))
            });
            ranked.push(RankedAttribution {
                proven,
                actor_rank,
                value,
                dot,
            });
            (seen_per_actor, ranked)
        },
    );
    ranked.sort_by(|left, right| {
        (!left.proven)
            .cmp(&(!right.proven))
            .then_with(|| left.actor_rank.cmp(&right.actor_rank))
            .then_with(|| Reverse(left.dot).cmp(&Reverse(right.dot)))
            .then_with(|| Reverse(&left.value).cmp(&Reverse(&right.value)))
    });
    let mut by_value = BTreeMap::<Bytes, Vec<EntryDot>>::new();
    for item in ranked {
        by_value.entry(item.value).or_default().push(item.dot);
        if by_value.len() == max_len {
            break;
        }
    }
    by_value
}

/// Return whether `proof` attests one of the surviving normalized `adds`, `registers`, or
/// `removes` maps in `O(log P)` time.
pub(in crate::dht::entry) fn matches_surviving_carrier_slot(
    proof: &SignedDataMutation,
    surviving_adds: &BTreeMap<(ElementDigest, Did), EntryDot>,
    surviving_registers: &BTreeMap<Did, EntryVersion>,
    surviving_removes: &BTreeMap<(ElementDigest, Did), EntryDot>,
) -> bool {
    match proof.key {
        DataProofKey::Add(digest, actor) => surviving_adds
            .get(&(digest, actor))
            .is_some_and(|dot| proof.matches_add(digest, *dot)),
        DataProofKey::Register(actor) => surviving_registers
            .get(&actor)
            .is_some_and(|floor| proof.matches_register(*floor)),
        DataProofKey::Remove(digest, actor) => surviving_removes
            .get(&(digest, actor))
            .is_some_and(|dot| proof.matches_remove(digest, *dot)),
    }
}

/// Index surviving `(register, co_registers)` and `tombstones` by actor slot in one pass.
pub(in crate::dht::entry) fn index_surviving_floors_and_removes(
    register: Option<EntryVersion>,
    co_registers: &[EntryVersion],
    tombstones: &[EntryTombstone],
) -> (
    BTreeMap<Did, EntryVersion>,
    BTreeMap<(ElementDigest, Did), EntryDot>,
) {
    let mut registers = BTreeMap::new();
    for floor in register.into_iter().chain(co_registers.iter().copied()) {
        if !floor.actor.is_default() {
            insert_max(&mut registers, floor.actor, floor);
        }
    }
    let mut removes = BTreeMap::new();
    for tombstone in tombstones {
        if !tombstone.dot.version.actor.is_default() {
            insert_max(
                &mut removes,
                (tombstone.element, tombstone.dot.version.actor),
                tombstone.dot,
            );
        }
    }
    (registers, removes)
}

/// Collect the surviving attributed `(ElementDigest, actor) -> EntryDot` map in one pass over
/// `data`, `dots`, and `co_dots`.
pub(in crate::dht::entry) fn collect_surviving_add_dots(
    data: &[Bytes],
    dots: &[EntryDot],
    co_dots: &[(u32, EntryDot)],
) -> BTreeMap<(ElementDigest, Did), EntryDot> {
    let digests = data
        .iter()
        .map(|value| ElementDigest(keccak256(value.as_ref())))
        .collect::<Vec<_>>();
    let mut surviving_adds = BTreeMap::new();
    for (&digest, &dot) in digests.iter().zip(dots.iter()) {
        if !dot.version.actor.is_default() {
            insert_max(&mut surviving_adds, (digest, dot.version.actor), dot);
        }
    }
    for &(co_idx, dot) in co_dots {
        if !dot.version.actor.is_default() {
            if let Some(&digest) = usize::try_from(co_idx)
                .ok()
                .and_then(|idx| digests.get(idx))
            {
                insert_max(&mut surviving_adds, (digest, dot.version.actor), dot);
            }
        }
    }
    surviving_adds
}
