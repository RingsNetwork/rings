//! The client's loop builder: a route's positions, one application per symbol hop and a value
//! become the loop's first cell and the key its reply is opened with (#834 D4, D5, D6', D7; #1404).

use std::array;

use rand::CryptoRng;
use rand::Rng;
use rand::RngCore;
use rings_aez::KeyError;
use rings_core::dht::Did;

use super::cell::OnionCell;
use super::cell::OnionClientError;
use super::cell::OnionCreditSurb;
use super::class::OnionLoopClass;
use super::header::OnionCompactHeader;
use super::header::OnionHeaderHop;
use super::header::OnionHeaderRoute;
use super::header::OnionHeaderRouteError;
use super::header::OnionLoopTag;
use super::layer::OnionApplication;
use super::layer::OnionLayer;
use super::layer::OnionLayerApplication;
use super::layer::OnionLayerHead;
use super::seed::OnionCarryKey;
use super::seed::OnionCarrySeed;
use super::seed::OnionSegmentSeed;
use crate::onion::circuit::OnionExpiry;
use crate::onion::circuit::OnionReplayNonce;
use crate::onion::OnionLoop;
use crate::onion::OnionLoopRole;
use crate::onion::OnionRouteHop;
use crate::onion::ONION_SEGMENT_RELAYS;

/// What the client keeps for one returning cell (D6'): the tag it arrives with, the key its
/// value opens under, and the expiry after which it can no longer arrive.
pub(crate) struct OnionReplyKey {
    /// `t_⋄`.
    pub(crate) tag: OnionLoopTag,
    /// `k_{c_n}`.
    pub(crate) key: OnionCarryKey,
    /// `x`: the entry is dropped once it has passed.
    pub(crate) expiry: OnionExpiry,
}

/// A loop's first cell, where it goes, and the reply key of its return.
pub(crate) struct OnionBuiltLoop {
    /// The guard, position 1, which the client hands the cell to.
    pub(crate) guard: Did,
    /// `χ_1 ‖ y_0`.
    pub(crate) cell: OnionCell,
    /// The key the returning value opens under.
    pub(crate) reply: OnionReplyKey,
}

/// Why the builder produced no loop.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum OnionBuildError {
    /// Every draw of a segment seed was weak (probability `~ 2^-499`).
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The positions are not a header route (length out of range).
    #[error(transparent)]
    Route(#[from] OnionHeaderRouteError),
    /// The value is too wide, or KEM encapsulation failed.
    #[error(transparent)]
    Client(#[from] OnionClientError),
    /// The applications do not match the loop's symbol positions, or the SURB path is not `s = 2` relays.
    #[error("the applications do not match the loop's symbol positions")]
    Shape,
}

/// The seeds of the segment being built: `σ_k`'s relay seeds and its consumer seed.
struct OnionOpenSegment {
    /// `σ_{k,j}` for the relays not yet placed, in visiting order.
    relays: array::IntoIter<OnionCarrySeed, ONION_SEGMENT_RELAYS>,
    /// `σ_{k,c}`.
    consumer: OnionCarrySeed,
}

impl OnionOpenSegment {
    /// The open segment of `σ_k`.
    fn of(seed: &OnionSegmentSeed) -> Self {
        let seeds = seed.seeds();
        Self {
            relays: seeds.relays.into_iter(),
            consumer: seeds.consumer,
        }
    }
}

/// Build the loop over `hops` that applies `applications` (one per symbol hop, in pipeline
/// order) and carries `value` into segment 0, in class `class`, expiring at `expiry`.
pub(crate) fn build_loop(
    hops: &OnionLoop<OnionRouteHop>,
    applications: &[OnionApplication],
    client: Did,
    class: OnionLoopClass,
    expiry: OnionExpiry,
    value: &[u8],
    rng: &mut (impl CryptoRng + RngCore),
) -> Result<OnionBuiltLoop, OnionBuildError> {
    let (first, first_keys) = OnionSegmentSeed::draw(rng)?;
    let mut segment = OnionOpenSegment::of(&first);
    let mut last = first;
    let roles = hops.roles().collect::<Vec<_>>();
    let nexts = roles
        .iter()
        .skip(1)
        .map(|(_, hop)| hop.did)
        .chain(core::iter::once(client));
    let mut positions = Vec::with_capacity(roles.len());
    for ((role, hop), next) in roles.iter().zip(nexts) {
        let (application, inbound, outbound) = match role {
            OnionLoopRole::Relay => (
                OnionLayerApplication::Relay,
                segment.relays.next().ok_or(OnionBuildError::Shape)?,
                OnionSegmentSeed::random(rng),
            ),
            OnionLoopRole::Symbol(k) => {
                let application = k
                    .checked_sub(1)
                    .and_then(|index| applications.get(index))
                    .ok_or(OnionBuildError::Shape)?;
                let (produced, _) = OnionSegmentSeed::draw(rng)?;
                let inbound = core::mem::replace(&mut segment, OnionOpenSegment::of(&produced));
                let outbound = OnionSegmentSeed::new(*produced.as_bytes());
                last = produced;
                (
                    OnionLayerApplication::Apply(application.clone()),
                    inbound.consumer,
                    outbound,
                )
            }
        };
        positions.push(OnionHeaderHop {
            public_key: hop.kem_public_key.clone(),
            layer: layer(application, next, hop, expiry, inbound, outbound, rng),
        });
    }
    if hops.shape().symbols() != applications.len() {
        return Err(OnionBuildError::Shape);
    }
    let route = OnionHeaderRoute::new(positions)?;
    let (cell, tag) = OnionCell::client(&route, class, &first_keys, value, rng)?;
    Ok(OnionBuiltLoop {
        guard: hops.guard().did,
        cell,
        reply: OnionReplyKey {
            tag,
            key: last.seeds().consumer.key()?,
            expiry,
        },
    })
}

/// Build a compact `2`-hop reply block over `path` (`[r_{1,1}, g]`) for batched `Credit` (D8, #1404).
pub(crate) fn build_surb<'h>(
    path: impl IntoIterator<Item = &'h OnionRouteHop>,
    client: Did,
    class: OnionLoopClass,
    expiry: OnionExpiry,
    rng: &mut (impl CryptoRng + RngCore),
) -> Result<(OnionCreditSurb, OnionReplyKey), OnionBuildError> {
    let path = path.into_iter().collect::<Vec<_>>();
    let [hop_1, hop_2]: [&OnionRouteHop; ONION_SEGMENT_RELAYS] = path
        .as_slice()
        .try_into()
        .map_err(|_| OnionBuildError::Shape)?;
    let (seed, _) = OnionSegmentSeed::draw(rng)?;
    let mut segment = OnionOpenSegment::of(&seed);
    let inbound_1 = segment.relays.next().ok_or(OnionBuildError::Shape)?;
    let inbound_2 = segment.relays.next().ok_or(OnionBuildError::Shape)?;
    let hops = [
        OnionHeaderHop {
            public_key: hop_1.kem_public_key.clone(),
            layer: layer(
                OnionLayerApplication::Relay,
                hop_2.did,
                hop_1,
                expiry,
                inbound_1,
                OnionSegmentSeed::random(rng),
                rng,
            ),
        },
        OnionHeaderHop {
            public_key: hop_2.kem_public_key.clone(),
            layer: layer(
                OnionLayerApplication::Relay,
                client,
                hop_2,
                expiry,
                inbound_2,
                OnionSegmentSeed::random(rng),
                rng,
            ),
        },
    ];
    let (header, tag) =
        OnionCompactHeader::build(hops, class, rng).map_err(OnionClientError::from)?;
    let key = seed.seeds().consumer.key()?;
    Ok((
        OnionCreditSurb::new(class, hop_1.did, header, seed, expiry),
        OnionReplyKey { tag, key, expiry },
    ))
}

/// Build the uniform layer of one position.
fn layer(
    application: OnionLayerApplication,
    next: Did,
    hop: &OnionRouteHop,
    expiry: OnionExpiry,
    inbound: OnionCarrySeed,
    outbound: OnionSegmentSeed,
    rng: &mut (impl CryptoRng + RngCore),
) -> OnionLayer {
    OnionLayer {
        head: OnionLayerHead {
            application,
            next,
            epoch: hop.process_epoch,
            expiry,
            nonce: OnionReplayNonce::new(rng.gen()),
        },
        inbound,
        outbound,
    }
}
