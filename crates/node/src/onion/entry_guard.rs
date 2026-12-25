//! Local onion entry-guard selection state.
//!
//! Entry guards are client-local privacy state. They deliberately live outside
//! Chord and are persisted only in the node's local storage backend.
//!
//! Guard policy (#911): the store is opened as a `RecordAuthority::DurableCache`, so a guard
//! write that completed survives a crash, while a guard record that is absent or does not decode
//! means "no guards yet": the storage retires it (logged at `warn`) and the selection below
//! re-selects from scratch. Losing the set costs one re-selection of the first hop; it never
//! fails a selection, which would take onion routing down for privacy state.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use rings_core::dht::Did;
use rings_core::measure::PeerQuality;
use rings_core::storage::KvStorageInterface;
#[cfg(all(test, not(target_family = "wasm")))]
use rings_core::utils::get_epoch_ms;
use serde::Deserialize;
use serde::Serialize;

use super::route::pick_weighted_index;
use super::route::RouteEntropy;
use super::OnionRouteHop;
use crate::error::Error;
use crate::error::Result;

/// Storage key prefix for persisted local entry-guard snapshots.
const ENTRY_GUARD_KEY_PREFIX: &str = "rings-node:onion-entry-guards";
/// Default number of entry guards maintained per network.
const DEFAULT_ENTRY_GUARD_COUNT: usize = 3;
/// Maximum lifetime a persisted entry guard is retained before rotation (30 days).
const ENTRY_GUARD_ROTATION_LIFETIME_MS: u128 = 30 * 24 * 60 * 60 * 1_000;
/// Grace window a persisted entry guard may remain absent from live snapshots before eviction
/// (24 hours).
const ENTRY_GUARD_UNREACHABLE_GRACE_MS: u128 = 24 * 60 * 60 * 1_000;
/// High-bit tag indicating a packed guard timestamp includes an unreachable-since value.
const PACKED_UNREACHABLE_TAG: u128 = 1_u128 << 127;
/// Bitmask for the low 64 bits storing `selected_at_ms` in compact serialization.
const PACKED_LOW_64_MASK: u128 = u64::MAX as u128;
/// Bitmask for the 63-bit `unreachable_since_ms` field in compact serialization.
const PACKED_HIGH_63_MASK: u128 = (1_u128 << 63) - 1;

/// Serialized local entry-guard snapshot.
///
/// This type is public so native and browser storage adapters can name the
/// concrete key-value value type, but its fields remain private because callers
/// should not construct or interpret guard state directly.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OnionEntryGuardState {
    /// Network identifier this guard set belongs to.
    network_id: u32,
    /// Persisted guard records in selection order.
    guards: Vec<OnionEntryGuardRecord>,
}

/// Local key-value storage for persisted onion entry guards.
pub type OnionEntryGuardStorage =
    Box<rings_runtime::maybe_send_sync!(dyn KvStorageInterface<OnionEntryGuardState>)>;

/// Persisted metadata for a single selected onion entry guard.
#[derive(Clone, Debug, Eq, PartialEq)]
struct OnionEntryGuardRecord {
    /// Peer DID of the entry guard.
    did: Did,
    /// Epoch timestamp in milliseconds when this guard was first selected.
    selected_at_ms: u128,
    /// Epoch timestamp in milliseconds when this guard was first observed unreachable.
    unreachable_since_ms: Option<u128>,
}

/// Human-readable serde representation of [`OnionEntryGuardRecord`].
#[derive(Deserialize, Serialize)]
struct HumanReadableGuardRecord {
    /// Peer DID of the entry guard.
    did: Did,
    /// Epoch timestamp in milliseconds when this guard was first selected.
    selected_at_ms: u128,
    /// Epoch timestamp in milliseconds when this guard was first observed unreachable.
    #[serde(default)]
    unreachable_since_ms: Option<u128>,
}

impl Serialize for OnionEntryGuardRecord {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where S: serde::Serializer {
        if serializer.is_human_readable() {
            HumanReadableGuardRecord {
                did: self.did,
                selected_at_ms: self.selected_at_ms,
                unreachable_since_ms: self.unreachable_since_ms,
            }
            .serialize(serializer)
        } else {
            let packed = self.unreachable_since_ms.map_or(
                self.selected_at_ms & !PACKED_UNREACHABLE_TAG,
                |unreachable_ms| {
                    PACKED_UNREACHABLE_TAG
                        | ((unreachable_ms & PACKED_HIGH_63_MASK) << 64)
                        | (self.selected_at_ms & PACKED_LOW_64_MASK)
                },
            );
            (self.did, packed).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for OnionEntryGuardRecord {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        if deserializer.is_human_readable() {
            HumanReadableGuardRecord::deserialize(deserializer).map(|r| Self {
                did: r.did,
                selected_at_ms: r.selected_at_ms,
                unreachable_since_ms: r.unreachable_since_ms,
            })
        } else {
            <(Did, u128)>::deserialize(deserializer).map(|(did, packed)| {
                let (selected_at_ms, unreachable_since_ms) =
                    match packed & PACKED_UNREACHABLE_TAG != 0 {
                        false => (packed, None),
                        true => (
                            packed & PACKED_LOW_64_MASK,
                            Some((packed >> 64) & PACKED_HIGH_63_MASK),
                        ),
                    };
                Self {
                    did,
                    selected_at_ms,
                    unreachable_since_ms,
                }
            })
        }
    }
}

/// Set of active entry-guard DIDs permitted for route selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OnionEntryGuardSet {
    /// Active guard peer DIDs.
    dids: BTreeSet<Did>,
}

impl OnionEntryGuardSet {
    /// Return whether `did` is in the active entry-guard set.
    pub(crate) fn contains(&self, did: Did) -> bool {
        self.dids.contains(&did)
    }
}

/// Number of consecutive circuit timeouts before a guard is evicted and cooled down.
pub(crate) const ENTRY_GUARD_MAX_CONSECUTIVE_TIMEOUTS: u8 = 3;
/// Duration in milliseconds an evicted guard remains in cooldown before re-selection.
pub(crate) const ENTRY_GUARD_TIMEOUT_COOLDOWN_MS: u128 = 5 * 60 * 1_000;

/// In-memory tracking of consecutive route timeouts and active cooldown windows per guard.
#[derive(Default)]
struct GuardTimeoutState {
    /// Consecutive timeout count keyed by `(network_id, guard_did)`.
    consecutive_timeouts: BTreeMap<(u32, Did), u8>,
    /// Cooldown expiration timestamp in milliseconds keyed by `(network_id, guard_did)`.
    cooldown_until_ms: BTreeMap<(u32, Did), u128>,
}

/// Persistent manager for local onion entry-guard selection, rotation, and timeout eviction.
///
/// Law (Lock order): `storage_gate ≺ timeout_state`. `storage_gate` serializes asynchronous
/// outcome recording and read-modify-write persistence across [`Self::record_route_outcome`],
/// [`Self::evict_guard_locked`], and [`Self::select_relay_guards_at`] so neither a concurrent
/// route selection nor a concurrent route success can interleave with an in-flight timeout
/// eviction; `timeout_state` is a synchronous leaf mutex never held across `.await`.
pub(crate) struct OnionEntryGuards {
    /// Durable cache backend storing [`OnionEntryGuardState`] snapshots.
    storage: OnionEntryGuardStorage,
    /// Optional local node DID used to namespace storage keys.
    local_did: Option<Did>,
    /// Desired number of persisted entry guards per network.
    target_guard_count: usize,
    /// Asynchronous RMW gate serializing persisted guard-set transitions.
    storage_gate: futures::lock::Mutex<()>,
    /// Synchronized in-memory timeout and cooldown tracker.
    timeout_state: std::sync::Mutex<GuardTimeoutState>,
}

impl OnionEntryGuards {
    /// Create a guard manager namespaced to `local_did` with the default target guard count.
    pub(crate) fn new_for_did(storage: OnionEntryGuardStorage, local_did: Did) -> Self {
        Self {
            storage,
            local_did: Some(local_did),
            target_guard_count: DEFAULT_ENTRY_GUARD_COUNT,
            storage_gate: futures::lock::Mutex::new(()),
            timeout_state: std::sync::Mutex::new(GuardTimeoutState::default()),
        }
    }

    #[cfg(all(test, not(all(feature = "browser", target_family = "wasm"))))]
    pub(crate) fn new_with_target_count(
        storage: OnionEntryGuardStorage,
        target_guard_count: usize,
    ) -> Self {
        Self {
            storage,
            local_did: None,
            target_guard_count: target_guard_count.max(1),
            storage_gate: futures::lock::Mutex::new(()),
            timeout_state: std::sync::Mutex::new(GuardTimeoutState::default()),
        }
    }

    /// Build the storage key for `network_id` and this node's optional `local_did`.
    fn state_key(&self, network_id: u32) -> String {
        entry_guard_state_key_for_did(network_id, self.local_did)
    }

    /// Record whether a circuit attempt whose entry guard was `guard` timed out or succeeded,
    /// evicting `guard` from `network_id`'s persisted guard set and cooling it down once it hits
    /// [`ENTRY_GUARD_MAX_CONSECUTIVE_TIMEOUTS`] consecutive timeouts.
    pub(crate) async fn record_route_outcome(
        &self,
        network_id: u32,
        guard: Did,
        timed_out: bool,
        now_ms: u128,
    ) -> Result<bool> {
        let _storage_turn = rings_core::utils::SlowLockGuard::acquire(
            "OnionEntryGuards::storage_gate",
            self.storage_gate.lock(),
        )
        .await;
        let should_evict = {
            let mut state = self.timeout_state.lock().map_err(|_| Error::Lock)?;
            state
                .cooldown_until_ms
                .retain(|_, until_ms| *until_ms > now_ms);
            if !timed_out {
                state.consecutive_timeouts.remove(&(network_id, guard));
                state.cooldown_until_ms.remove(&(network_id, guard));
                false
            } else {
                let count = state
                    .consecutive_timeouts
                    .entry((network_id, guard))
                    .or_insert(0);
                *count = count.saturating_add(1);
                if *count >= ENTRY_GUARD_MAX_CONSECUTIVE_TIMEOUTS {
                    state.consecutive_timeouts.remove(&(network_id, guard));
                    state.cooldown_until_ms.insert(
                        (network_id, guard),
                        now_ms.saturating_add(ENTRY_GUARD_TIMEOUT_COOLDOWN_MS),
                    );
                    true
                } else {
                    false
                }
            }
        };
        if should_evict {
            self.evict_guard_locked(network_id, guard).await
        } else {
            Ok(false)
        }
    }

    /// Remove `guard` from `network_id`'s persisted entry-guard set while `storage_gate` is held.
    async fn evict_guard_locked(&self, network_id: u32, guard: Did) -> Result<bool> {
        let key = self.state_key(network_id);
        let Some(mut stored) = self
            .storage
            .get(&key)
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .filter(|state| state.network_id == network_id)
        else {
            return Ok(false);
        };
        let before = stored.guards.len();
        stored.guards.retain(|record| record.did != guard);
        if stored.guards.len() == before {
            return Ok(false);
        }
        self.storage
            .put(&key, &stored)
            .await
            .map_err(|e| Error::Storage(e.into()))?;
        Ok(true)
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) async fn select_relay_guards(
        &self,
        network_id: u32,
        relays: &[OnionRouteHop],
        qualities: &[(Did, PeerQuality)],
        entropy: &mut impl RouteEntropy,
        first_hop_permitted: impl Fn(Did) -> bool,
    ) -> Result<OnionEntryGuardSet> {
        self.select_relay_guards_at(
            network_id,
            relays,
            qualities,
            get_epoch_ms(),
            entropy,
            first_hop_permitted,
        )
        .await
    }

    /// Reconcile and persist the entry-guard set for `network_id` at `now_ms`, returning the active guard DIDs.
    pub(crate) async fn select_relay_guards_at(
        &self,
        network_id: u32,
        relays: &[OnionRouteHop],
        qualities: &[(Did, PeerQuality)],
        now_ms: u128,
        entropy: &mut impl RouteEntropy,
        first_hop_permitted: impl Fn(Did) -> bool,
    ) -> Result<OnionEntryGuardSet> {
        let _storage_turn = rings_core::utils::SlowLockGuard::acquire(
            "OnionEntryGuards::storage_gate",
            self.storage_gate.lock(),
        )
        .await;
        let key = self.state_key(network_id);
        let stored = self
            .storage
            .get(&key)
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .filter(|state| state.network_id == network_id);
        let quality_by_did = qualities.iter().copied().collect::<BTreeMap<_, _>>();
        let raw_eligible_dids = eligible_guard_dids(relays, &quality_by_did, &first_hop_permitted);
        let eligible_dids = {
            let mut state = self.timeout_state.lock().map_err(|_| Error::Lock)?;
            state
                .cooldown_until_ms
                .retain(|_, until_ms| *until_ms > now_ms);
            let cooled = raw_eligible_dids
                .iter()
                .copied()
                .filter(|did| {
                    state
                        .cooldown_until_ms
                        .get(&(network_id, *did))
                        .is_none_or(|until_ms| *until_ms <= now_ms)
                })
                .collect::<BTreeSet<_>>();
            if cooled.is_empty() {
                raw_eligible_dids
            } else {
                cooled
            }
        };
        let next = reconcile_guard_state(
            network_id,
            stored,
            &eligible_dids,
            &quality_by_did,
            self.target_guard_count,
            now_ms,
            entropy,
        );
        self.persist_if_changed(&key, &next.previous, &next.state)
            .await?;
        Ok(next.set)
    }

    /// Write `state` to local storage under `key` only if it differs from `previous`.
    async fn persist_if_changed(
        &self,
        key: &str,
        previous: &Option<OnionEntryGuardState>,
        state: &OnionEntryGuardState,
    ) -> Result<()> {
        if previous.as_ref() != Some(state) {
            self.storage
                .put(key, state)
                .await
                .map_err(|e| Error::Storage(e.into()))?;
        }
        Ok(())
    }
}

/// Output of reconciling persisted entry guards against the current eligible relay set.
struct ReconciledGuards {
    /// Previously persisted state loaded from storage, if any.
    previous: Option<OnionEntryGuardState>,
    /// Updated guard state to persist.
    state: OnionEntryGuardState,
    /// Active guard DIDs to allow for the current route selection.
    set: OnionEntryGuardSet,
}

impl OnionEntryGuardRecord {
    /// Return whether this guard has not yet exceeded its rotation lifetime at `now_ms`.
    fn is_within_rotation_lifetime(&self, now_ms: u128) -> bool {
        now_ms.saturating_sub(self.selected_at_ms) < ENTRY_GUARD_ROTATION_LIFETIME_MS
    }

    /// Reconcile this guard record against `eligible_dids` at `now_ms`, returning `None` if rotated or evicted.
    fn reconciled_at(&self, now_ms: u128, eligible_dids: &BTreeSet<Did>) -> Option<Self> {
        if !self.is_within_rotation_lifetime(now_ms) {
            return None;
        }
        if eligible_dids.contains(&self.did) {
            return Some(Self {
                did: self.did,
                selected_at_ms: self.selected_at_ms,
                unreachable_since_ms: None,
            });
        }
        let unreachable_since_ms = self.unreachable_since_ms.unwrap_or(now_ms);
        if now_ms.saturating_sub(unreachable_since_ms) < ENTRY_GUARD_UNREACHABLE_GRACE_MS {
            Some(Self {
                did: self.did,
                selected_at_ms: self.selected_at_ms,
                unreachable_since_ms: Some(unreachable_since_ms),
            })
        } else {
            None
        }
    }
}

/// Sample one quality-weighted DID from `eligible_dids` not matched by `excluded`.
fn pick_next_weighted_candidate(
    eligible_dids: &BTreeSet<Did>,
    excluded: impl Fn(Did) -> bool,
    quality_by_did: &BTreeMap<Did, PeerQuality>,
    entropy: &mut impl RouteEntropy,
) -> Option<Did> {
    let remaining = eligible_dids
        .iter()
        .copied()
        .filter(|&did| !excluded(did))
        .collect::<Vec<_>>();
    pick_weighted_index(&remaining, quality_by_did, entropy)
        .and_then(|index| remaining.get(index).copied())
}

/// Reconcile `previous` guard records against `eligible_dids`, refilling up to `target_guard_count`.
fn reconcile_guard_state(
    network_id: u32,
    previous: Option<OnionEntryGuardState>,
    eligible_dids: &BTreeSet<Did>,
    quality_by_did: &BTreeMap<Did, PeerQuality>,
    target_guard_count: usize,
    now_ms: u128,
    entropy: &mut impl RouteEntropy,
) -> ReconciledGuards {
    let mut guard_dids = BTreeSet::new();
    let mut retained = Vec::new();
    if let Some(state) = previous.as_ref() {
        for guard in &state.guards {
            if guard_dids.contains(&guard.did) {
                continue;
            }
            if let Some(reconciled) = guard.reconciled_at(now_ms, eligible_dids) {
                guard_dids.insert(reconciled.did);
                retained.push(reconciled);
            }
        }
    }

    let needed_retained = target_guard_count.saturating_sub(retained.len());
    for _ in 0..needed_retained {
        let Some(did) = pick_next_weighted_candidate(
            eligible_dids,
            |did| guard_dids.contains(&did),
            quality_by_did,
            entropy,
        ) else {
            break;
        };
        guard_dids.insert(did);
        retained.push(OnionEntryGuardRecord {
            did,
            selected_at_ms: now_ms,
            unreachable_since_ms: None,
        });
    }

    // 1-in-K gate (#1180, #1224): route solely through reachable persisted guards whenever at
    // least one persisted guard is eligible; sample unpersisted fallback candidates only when
    // every persisted guard is currently ineligible (`active_dids.is_empty()`).
    let mut active_dids = retained
        .iter()
        .filter(|guard| eligible_dids.contains(&guard.did))
        .map(|guard| guard.did)
        .collect::<BTreeSet<_>>();
    if active_dids.is_empty() {
        for _ in 0..target_guard_count {
            let Some(picked) = pick_next_weighted_candidate(
                eligible_dids,
                |did| active_dids.contains(&did) || guard_dids.contains(&did),
                quality_by_did,
                entropy,
            ) else {
                break;
            };
            active_dids.insert(picked);
        }
    }

    let state = OnionEntryGuardState {
        network_id,
        guards: retained,
    };
    ReconciledGuards {
        previous,
        state,
        set: OnionEntryGuardSet { dids: active_dids },
    }
}

/// Filter `relays` to permitted first-hop DIDs, preferring non-degraded peers when available.
fn eligible_guard_dids(
    relays: &[OnionRouteHop],
    quality_by_did: &BTreeMap<Did, PeerQuality>,
    first_hop_permitted: &impl Fn(Did) -> bool,
) -> BTreeSet<Did> {
    let live = relays
        .iter()
        .map(|hop| hop.did)
        .filter(|&did| first_hop_permitted(did))
        .collect::<BTreeSet<_>>();
    let preferred = live
        .iter()
        .copied()
        .filter(|did| quality_by_did.get(did) != Some(&PeerQuality::Degraded))
        .collect::<BTreeSet<_>>();
    if preferred.is_empty() {
        live
    } else {
        preferred
    }
}

#[cfg(all(test, not(all(feature = "browser", target_family = "wasm"))))]
fn entry_guard_state_key(network_id: u32) -> String {
    entry_guard_state_key_for_did(network_id, None)
}

/// Format the local storage key for `network_id` and an optional `local_did`.
fn entry_guard_state_key_for_did(network_id: u32, local_did: Option<Did>) -> String {
    match local_did {
        Some(did) => format!("{ENTRY_GUARD_KEY_PREFIX}:network:{network_id}:did:{did}"),
        None => format!("{ENTRY_GUARD_KEY_PREFIX}:network:{network_id}"),
    }
}

#[cfg(all(test, not(all(feature = "browser", target_family = "wasm"))))]
mod tests {
    use std::collections::VecDeque;

    use rings_core::ecc::SecretKey;
    use rings_core::storage::file::FileStorage;
    use rings_core::storage::KvStorageScan;
    use rings_core::storage::MemStorage;
    use rings_core::storage::RecordAuthority;
    use uuid::Uuid;

    use super::*;
    use crate::onion::OnionProcessEpoch;
    use crate::prelude::DelegateeKey;

    struct FixedEntropy {
        values: VecDeque<u64>,
    }

    impl FixedEntropy {
        fn new(values: impl IntoIterator<Item = u64>) -> Self {
            Self {
                values: values.into_iter().collect(),
            }
        }
    }

    impl RouteEntropy for FixedEntropy {
        fn next_u64(&mut self) -> u64 {
            self.values.pop_front().unwrap_or(0)
        }
    }

    fn relay() -> Result<OnionRouteHop> {
        let delegatee_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
        let kem_pk = crate::onion::tests::fixture::fixture_kem_for_delegatee(&delegatee_key)
            .public_key()
            .map_err(|e| Error::CoreError(e.into()))?;
        Ok(OnionRouteHop::new(
            delegatee_key.delegator_did(),
            delegatee_key.delegatee_public_key(),
            kem_pk,
            OnionProcessEpoch::new([7; 16]),
        ))
    }

    fn storage() -> OnionEntryGuardStorage {
        Box::new(MemStorage::new())
    }

    /// The entry-guard store at `root`, opened as the daemon opens it: a durable cache (#911).
    async fn durable_cache(root: &std::path::Path) -> Result<FileStorage> {
        Ok(
            FileStorage::new_with_cap_path_and_authority(4096, root, RecordAuthority::DurableCache)
                .await?,
        )
    }

    #[tokio::test]
    async fn test_entry_guards_remain_stable_across_repeated_selection() -> Result<()> {
        let relays = vec![relay()?, relay()?, relay()?];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let mut first_entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards(7, &relays, &[], &mut first_entropy, |_| true)
            .await?;
        let mut second_entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
        let second = manager
            .select_relay_guards(7, &relays, &[], &mut second_entropy, |_| true)
            .await?;

        assert_eq!(first, second);
        assert_eq!(first.dids.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_entry_guards_fail_over_when_guard_degrades() -> Result<()> {
        let relays = vec![relay()?, relay()?, relay()?];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let mut first_entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards(7, &relays, &[], &mut first_entropy, |_| true)
            .await?;
        let mut guard_iter = first.dids.iter().copied();
        let degraded_did = guard_iter.next().ok_or(Error::InvalidData)?;
        let healthy_guard_did = guard_iter.next().ok_or(Error::InvalidData)?;
        assert!(first.contains(degraded_did));

        // 1-in-K gate (#1224): while `healthy_guard_did` remains reachable, route solely through
        // that persisted guard without padding active guards with unpersisted relays.
        let mut second_entropy = FixedEntropy::new([0]);
        let second = manager
            .select_relay_guards(
                7,
                &relays,
                &[(degraded_did, PeerQuality::Degraded)],
                &mut second_entropy,
                |_| true,
            )
            .await?;

        assert_eq!(second.dids, BTreeSet::from([healthy_guard_did]));

        // Once all persisted guards are degraded, fallback samples unpersisted healthy candidates.
        let mut third_entropy = FixedEntropy::new([0]);
        let third = manager
            .select_relay_guards(
                7,
                &relays,
                &[
                    (degraded_did, PeerQuality::Degraded),
                    (healthy_guard_did, PeerQuality::Degraded),
                ],
                &mut third_entropy,
                |_| true,
            )
            .await?;
        assert!(!third.contains(degraded_did));
        assert!(!third.contains(healthy_guard_did));
        assert_eq!(third.dids.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_first_hop_permitted_exclusion_marks_guard_unreachable_and_evicts_after_grace(
    ) -> Result<()> {
        let r0 = relay()?;
        let r1 = relay()?;
        let r2 = relay()?;
        let all_relays = vec![r0, r1, r2];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let t0 = 10_000;

        let mut first_entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards_at(7, &all_relays, &[], t0, &mut first_entropy, |_| true)
            .await?;
        assert_eq!(first.dids.len(), 2);

        let mut guard_iter = first.dids.iter().copied();
        let excluded_did = guard_iter.next().ok_or(Error::InvalidData)?;
        let connected_guard_did = guard_iter.next().ok_or(Error::InvalidData)?;
        let t_disconnected = t0 + 1_000;
        let mut second_entropy = FixedEntropy::new([0]);
        let second = manager
            .select_relay_guards_at(
                7,
                &all_relays,
                &[],
                t_disconnected,
                &mut second_entropy,
                |did| did != excluded_did,
            )
            .await?;

        // 1-in-K gate: only the connected persisted guard is active; no unpersisted relay is mixed.
        assert_eq!(second.dids, BTreeSet::from([connected_guard_did]));

        let persisted = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert_eq!(
            persisted
                .guards
                .iter()
                .map(|guard| guard.did)
                .collect::<BTreeSet<_>>(),
            first.dids
        );
        let excluded_record = persisted
            .guards
            .iter()
            .find(|guard| guard.did == excluded_did)
            .ok_or(Error::InvalidData)?;
        assert_eq!(excluded_record.selected_at_ms, t0);
        assert_eq!(excluded_record.unreachable_since_ms, Some(t_disconnected));

        // After 24h without a direct transport link, the unreachable guard is evicted and rotated.
        let t_evict = t_disconnected + ENTRY_GUARD_UNREACHABLE_GRACE_MS;
        let mut third_entropy = FixedEntropy::new([0]);
        let after_grace = manager
            .select_relay_guards_at(7, &all_relays, &[], t_evict, &mut third_entropy, |did| {
                did != excluded_did
            })
            .await?;
        assert!(!after_grace.contains(excluded_did));
        assert_eq!(after_grace.dids.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_entry_guard_survives_single_snapshot_miss_and_reuses_on_reappearance(
    ) -> Result<()> {
        let r0 = relay()?;
        let r1 = relay()?;
        let r2 = relay()?;
        let all_relays = vec![r0, r1, r2];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let t0 = 10_000;

        let mut first_entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards_at(7, &all_relays, &[], t0, &mut first_entropy, |_| true)
            .await?;
        assert_eq!(first.dids.len(), 2);

        let missing_did = first
            .dids
            .iter()
            .next()
            .copied()
            .ok_or(Error::InvalidData)?;
        let surviving_did = first
            .dids
            .iter()
            .copied()
            .find(|did| *did != missing_did)
            .ok_or(Error::InvalidData)?;
        let snapshot_without_missing = all_relays
            .iter()
            .filter(|hop| hop.did != missing_did)
            .cloned()
            .collect::<Vec<_>>();

        let t_miss = t0 + 90_000;
        let mut miss_entropy = FixedEntropy::new([0, 0]);
        let during_miss = manager
            .select_relay_guards_at(
                7,
                &snapshot_without_missing,
                &[],
                t_miss,
                &mut miss_entropy,
                |_| true,
            )
            .await?;
        assert_eq!(during_miss.dids, BTreeSet::from([surviving_did]));

        let persisted_during_miss = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert_eq!(
            persisted_during_miss
                .guards
                .iter()
                .map(|guard| guard.did)
                .collect::<BTreeSet<_>>(),
            first.dids
        );
        let missing_record = persisted_during_miss
            .guards
            .iter()
            .find(|guard| guard.did == missing_did)
            .ok_or(Error::InvalidData)?;
        assert_eq!(missing_record.selected_at_ms, t0);
        assert_eq!(missing_record.unreachable_since_ms, Some(t_miss));

        let t_reappear = t_miss + 90_000;
        let mut reappear_entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
        let after_reappear = manager
            .select_relay_guards_at(
                7,
                &all_relays,
                &[],
                t_reappear,
                &mut reappear_entropy,
                |_| true,
            )
            .await?;
        assert_eq!(after_reappear, first);

        let persisted_after_reappear = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert!(persisted_after_reappear
            .guards
            .iter()
            .all(|guard| guard.selected_at_ms == t0 && guard.unreachable_since_ms.is_none()));
        Ok(())
    }

    #[tokio::test]
    async fn test_entry_guard_all_missing_uses_fallback_without_evicting_persisted_roster(
    ) -> Result<()> {
        let r0 = relay()?;
        let r1 = relay()?;
        let r2 = relay()?;
        let r3 = relay()?;
        let initial_relays = vec![r0.clone(), r1.clone()];
        let fallback_relays = vec![r2.clone(), r3.clone()];
        let all_relays = vec![r0.clone(), r1.clone(), r2.clone(), r3.clone()];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let t0 = 10_000;

        let mut first_entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards_at(7, &initial_relays, &[], t0, &mut first_entropy, |_| true)
            .await?;
        assert_eq!(first.dids, BTreeSet::from([r0.did, r1.did]));

        let t_miss = t0 + 30_000;
        let mut fallback_entropy = FixedEntropy::new([0, 0]);
        let fallback = manager
            .select_relay_guards_at(
                7,
                &fallback_relays,
                &[],
                t_miss,
                &mut fallback_entropy,
                |_| true,
            )
            .await?;
        assert_eq!(fallback.dids, BTreeSet::from([r2.did, r3.did]));

        let persisted_during_miss = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert_eq!(
            persisted_during_miss
                .guards
                .iter()
                .map(|guard| guard.did)
                .collect::<BTreeSet<_>>(),
            first.dids
        );

        let t_recover = t_miss + 30_000;
        let mut recover_entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
        let recovered = manager
            .select_relay_guards_at(7, &all_relays, &[], t_recover, &mut recover_entropy, |_| {
                true
            })
            .await?;
        assert_eq!(recovered, first);
        Ok(())
    }

    #[tokio::test]
    async fn test_entry_guard_eviction_and_rotation_follow_deterministic_time_bounds() -> Result<()>
    {
        let r0 = relay()?;
        let r1 = relay()?;
        let r2 = relay()?;
        let initial_relays = vec![r0.clone(), r1.clone()];
        let replacement_relays = vec![r1.clone(), r2.clone()];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 2);
        let t0 = 100_000;

        let mut entropy = FixedEntropy::new([0, 0]);
        let first = manager
            .select_relay_guards_at(7, &initial_relays, &[], t0, &mut entropy, |_| true)
            .await?;
        assert_eq!(first.dids, BTreeSet::from([r0.did, r1.did]));

        let t_miss = t0 + 1_000;
        let _ = manager
            .select_relay_guards_at(7, &replacement_relays, &[], t_miss, &mut entropy, |_| true)
            .await?;

        let before_grace_end = t_miss + ENTRY_GUARD_UNREACHABLE_GRACE_MS - 1;
        let before_eviction = manager
            .select_relay_guards_at(
                7,
                &replacement_relays,
                &[],
                before_grace_end,
                &mut entropy,
                |_| true,
            )
            .await?;
        assert_eq!(before_eviction.dids, BTreeSet::from([r1.did]));
        let persisted_before_eviction = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert_eq!(
            persisted_before_eviction
                .guards
                .iter()
                .map(|guard| guard.did)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([r0.did, r1.did])
        );

        let at_grace_end = t_miss + ENTRY_GUARD_UNREACHABLE_GRACE_MS;
        let after_eviction = manager
            .select_relay_guards_at(
                7,
                &replacement_relays,
                &[],
                at_grace_end,
                &mut entropy,
                |_| true,
            )
            .await?;
        assert_eq!(after_eviction.dids, BTreeSet::from([r1.did, r2.did]));
        let persisted_after_eviction = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        assert_eq!(
            persisted_after_eviction
                .guards
                .iter()
                .map(|guard| guard.did)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([r1.did, r2.did])
        );

        let before_r1_rotation = t0 + ENTRY_GUARD_ROTATION_LIFETIME_MS - 1;
        let _ = manager
            .select_relay_guards_at(
                7,
                &replacement_relays,
                &[],
                before_r1_rotation,
                &mut entropy,
                |_| true,
            )
            .await?;
        let persisted_before_rotation = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        let r1_before = persisted_before_rotation
            .guards
            .iter()
            .find(|guard| guard.did == r1.did)
            .ok_or(Error::InvalidData)?;
        assert_eq!(r1_before.selected_at_ms, t0);

        let at_r1_rotation = t0 + ENTRY_GUARD_ROTATION_LIFETIME_MS;
        let _ = manager
            .select_relay_guards_at(
                7,
                &replacement_relays,
                &[],
                at_r1_rotation,
                &mut entropy,
                |_| true,
            )
            .await?;
        let persisted_after_rotation = manager
            .storage
            .get(&entry_guard_state_key(7))
            .await
            .map_err(|e| Error::Storage(e.into()))?
            .ok_or(Error::InvalidData)?;
        let r1_after = persisted_after_rotation
            .guards
            .iter()
            .find(|guard| guard.did == r1.did)
            .ok_or(Error::InvalidData)?;
        assert_eq!(r1_after.selected_at_ms, at_r1_rotation);
        Ok(())
    }

    #[tokio::test]
    async fn test_entry_guards_persist_across_storage_reopen() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rings-entry-guards-{}", Uuid::new_v4()));
        let relays = vec![relay()?, relay()?, relay()?];
        let first = {
            let storage = Box::new(durable_cache(&root).await?) as OnionEntryGuardStorage;
            let manager = OnionEntryGuards::new_with_target_count(storage, 2);
            let mut entropy = FixedEntropy::new([0, 0]);
            manager
                .select_relay_guards(7, &relays, &[], &mut entropy, |_| true)
                .await?
        };
        let second = {
            let storage = Box::new(durable_cache(&root).await?) as OnionEntryGuardStorage;
            let manager = OnionEntryGuards::new_with_target_count(storage, 2);
            let mut entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
            manager
                .select_relay_guards(7, &relays, &[], &mut entropy, |_| true)
                .await?
        };
        let _ = std::fs::remove_dir_all(root);

        assert_eq!(first, second);
        Ok(())
    }

    /// Guard policy (#911): a torn guard record, which a crash cannot leave in a durable cache
    /// but a loss outside the store can, is retired and the set re-selected from scratch, never
    /// an error that takes onion routing down; the re-selected set is persisted whole.
    #[tokio::test]
    async fn test_a_torn_guard_record_is_reselected_end_to_end() -> Result<()> {
        let root = std::env::temp_dir().join(format!("rings-entry-guards-{}", Uuid::new_v4()));
        let relays = vec![relay()?, relay()?, relay()?];
        let record = {
            let storage = durable_cache(&root).await?;
            let record = <FileStorage as KvStorageScan<OnionEntryGuardState>>::record_name(
                &storage,
                &entry_guard_state_key(7),
            );
            let manager = OnionEntryGuards::new_with_target_count(Box::new(storage), 2);
            let mut entropy = FixedEntropy::new([0, 0]);
            manager
                .select_relay_guards(7, &relays, &[], &mut entropy, |_| true)
                .await?;
            root.join(record)
        };
        let io = |error| Error::Storage(rings_core::error::Error::ServiceIOError(error));
        let whole = std::fs::read(&record).map_err(io)?;
        std::fs::write(&record, whole.get(..whole.len() / 2).unwrap_or_default()).map_err(io)?;

        let reselected = {
            let manager =
                OnionEntryGuards::new_with_target_count(Box::new(durable_cache(&root).await?), 2);
            let mut entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
            manager
                .select_relay_guards(7, &relays, &[], &mut entropy, |_| true)
                .await?
        };
        let reopened = {
            let manager =
                OnionEntryGuards::new_with_target_count(Box::new(durable_cache(&root).await?), 2);
            let mut entropy = FixedEntropy::new([0, 0]);
            manager
                .select_relay_guards(7, &relays, &[], &mut entropy, |_| true)
                .await?
        };
        let _ = std::fs::remove_dir_all(root);

        assert_eq!(reselected.dids.len(), 2);
        assert_eq!(reopened, reselected);
        Ok(())
    }

    #[tokio::test]
    async fn test_legacy_two_field_native_guard_record_migrates_across_storage_reopen() -> Result<()>
    {
        #[derive(Deserialize, Serialize)]
        struct LegacyGuardRecord {
            did: Did,
            selected_at_ms: u128,
        }
        #[derive(Deserialize, Serialize)]
        struct LegacyGuardState {
            network_id: u32,
            guards: Vec<LegacyGuardRecord>,
        }

        let root = std::env::temp_dir().join(format!("rings-entry-guards-{}", Uuid::new_v4()));
        let r0 = relay()?;
        let r1 = relay()?;
        let r2 = relay()?;
        let relays = vec![r0.clone(), r1.clone(), r2];
        let t0 = 50_000_u128;
        {
            let legacy_store = FileStorage::new_with_cap_path_and_authority(
                4096,
                &root,
                RecordAuthority::DurableCache,
            )
            .await?;
            KvStorageInterface::<LegacyGuardState>::put(
                &legacy_store,
                &entry_guard_state_key(7),
                &LegacyGuardState {
                    network_id: 7,
                    guards: vec![
                        LegacyGuardRecord {
                            did: r0.did,
                            selected_at_ms: t0,
                        },
                        LegacyGuardRecord {
                            did: r1.did,
                            selected_at_ms: t0,
                        },
                    ],
                },
            )
            .await
            .map_err(|e| Error::Storage(e.into()))?;
        }
        let reopened = {
            let manager =
                OnionEntryGuards::new_with_target_count(Box::new(durable_cache(&root).await?), 2);
            let mut entropy = FixedEntropy::new([u64::MAX, u64::MAX]);
            manager
                .select_relay_guards_at(7, &relays, &[], t0 + 1_000, &mut entropy, |_| true)
                .await?
        };
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(reopened.dids, BTreeSet::from([r0.did, r1.did]));
        Ok(())
    }

    #[tokio::test]
    async fn test_degraded_permitted_first_hop_fallback_preserved_when_unpermitted_relay_is_healthy(
    ) -> Result<()> {
        let direct = relay()?;
        let indirect = relay()?;
        let relays = vec![direct.clone(), indirect.clone()];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 1);
        let mut entropy = FixedEntropy::new([0]);
        let selected = manager
            .select_relay_guards_at(
                7,
                &relays,
                &[
                    (direct.did, PeerQuality::Degraded),
                    (indirect.did, PeerQuality::Healthy),
                ],
                10_000,
                &mut entropy,
                |did| did == direct.did,
            )
            .await?;
        assert_eq!(selected.dids, BTreeSet::from([direct.did]));
        Ok(())
    }

    #[tokio::test]
    async fn test_three_consecutive_timeouts_evict_and_rotate_stuck_entry_guard() -> Result<()> {
        let dead_end = relay()?;
        let bridge = relay()?;
        let relays = vec![dead_end.clone(), bridge.clone()];
        let manager = OnionEntryGuards::new_with_target_count(storage(), 1);
        let t0 = 100_000_u128;

        let mut entropy = FixedEntropy::new([0]);
        let initial = manager
            .select_relay_guards_at(7, &relays, &[], t0, &mut entropy, |_| true)
            .await?;
        assert_eq!(initial.dids.len(), 1);
        let first_guard = *initial.dids.iter().next().expect("initial guard");
        let fallback_guard = if first_guard == dead_end.did {
            bridge.did
        } else {
            dead_end.did
        };

        // Two consecutive timeouts followed by a success reset the counter without evicting.
        assert!(
            !manager
                .record_route_outcome(7, first_guard, true, t0 + 1_000)
                .await?
        );
        assert!(
            !manager
                .record_route_outcome(7, first_guard, true, t0 + 2_000)
                .await?
        );
        assert!(
            !manager
                .record_route_outcome(7, first_guard, false, t0 + 3_000)
                .await?
        );

        // Three consecutive timeouts evict the stuck guard and cool it down so selection rotates
        // to the alternative direct relay even while `first_guard` remains connected.
        assert!(
            !manager
                .record_route_outcome(7, first_guard, true, t0 + 4_000)
                .await?
        );
        assert!(
            !manager
                .record_route_outcome(7, first_guard, true, t0 + 5_000)
                .await?
        );
        assert!(
            manager
                .record_route_outcome(7, first_guard, true, t0 + 6_000)
                .await?
        );

        let mut rotate_entropy = FixedEntropy::new([0]);
        let rotated = manager
            .select_relay_guards_at(7, &relays, &[], t0 + 7_000, &mut rotate_entropy, |_| true)
            .await?;
        assert_eq!(rotated.dids, BTreeSet::from([fallback_guard]));

        // If `first_guard` is the ONLY permitted first hop, cooldown fails open rather than
        // stranding a single-relay node.
        let mut single_entropy = FixedEntropy::new([0]);
        let single = manager
            .select_relay_guards_at(7, &relays, &[], t0 + 8_000, &mut single_entropy, |did| {
                did == first_guard
            })
            .await?;
        assert_eq!(single.dids, BTreeSet::from([first_guard]));
        Ok(())
    }

    #[derive(Clone)]
    struct SharedMemGuardStorage(std::sync::Arc<MemStorage<OnionEntryGuardState>>);

    #[async_trait::async_trait]
    impl KvStorageInterface<OnionEntryGuardState> for SharedMemGuardStorage {
        async fn get(
            &self,
            key: &str,
        ) -> rings_core::storage::Result<Option<OnionEntryGuardState>> {
            self.0.get(key).await
        }

        async fn put(
            &self,
            key: &str,
            value: &OnionEntryGuardState,
        ) -> rings_core::storage::Result<()> {
            self.0.put(key, value).await
        }

        async fn get_all(
            &self,
        ) -> rings_core::storage::Result<Vec<(String, OnionEntryGuardState)>> {
            self.0.get_all().await
        }

        async fn remove(&self, key: &str) -> rings_core::storage::Result<()> {
            self.0.remove(key).await
        }

        async fn clear(&self) -> rings_core::storage::Result<()> {
            self.0.clear().await
        }

        async fn count(&self) -> rings_core::storage::Result<u32> {
            self.0.count().await
        }
    }

    #[tokio::test]
    async fn test_did_scoped_entry_guards_do_not_collide_over_shared_storage() -> Result<()> {
        let shared = SharedMemGuardStorage(std::sync::Arc::new(
            MemStorage::<OnionEntryGuardState>::new(),
        ));
        let did_a: Did = SecretKey::random().address().into();
        let did_b: Did = SecretKey::random().address().into();
        assert_ne!(did_a, did_b);

        let manager_a = OnionEntryGuards::new_for_did(Box::new(shared.clone()), did_a);
        let manager_b = OnionEntryGuards::new_for_did(Box::new(shared), did_b);

        let relay_a = relay()?;
        let relay_b = relay()?;
        let mut entropy_a = FixedEntropy::new([0]);
        let set_a = manager_a
            .select_relay_guards_at(
                1,
                std::slice::from_ref(&relay_a),
                &[],
                10_000,
                &mut entropy_a,
                |_| true,
            )
            .await?;
        assert_eq!(set_a.dids, BTreeSet::from([relay_a.did]));

        let mut entropy_b = FixedEntropy::new([0]);
        let set_b = manager_b
            .select_relay_guards_at(
                1,
                std::slice::from_ref(&relay_b),
                &[],
                10_000,
                &mut entropy_b,
                |_| true,
            )
            .await?;
        assert_eq!(set_b.dids, BTreeSet::from([relay_b.did]));

        // Re-reading `did_a`'s guards when both relays are eligible keeps `relay_a` pinned.
        let mut recheck_entropy = FixedEntropy::new([0]);
        let rechecked_a = manager_a
            .select_relay_guards_at(
                1,
                &[relay_a.clone(), relay_b],
                &[],
                11_000,
                &mut recheck_entropy,
                |_| true,
            )
            .await?;
        assert!(rechecked_a.contains(relay_a.did));
        Ok(())
    }

    #[tokio::test]
    async fn test_concurrent_evict_and_select_do_not_resurrect_evicted_guard() -> Result<()> {
        struct GatedPutStorage {
            inner: MemStorage<OnionEntryGuardState>,
            put_entered: tokio::sync::Notify,
            put_release: tokio::sync::Notify,
            gate_first_put: std::sync::atomic::AtomicBool,
        }

        #[async_trait::async_trait]
        impl KvStorageInterface<OnionEntryGuardState> for std::sync::Arc<GatedPutStorage> {
            async fn get(
                &self,
                key: &str,
            ) -> rings_core::storage::Result<Option<OnionEntryGuardState>> {
                self.inner.get(key).await
            }

            async fn put(
                &self,
                key: &str,
                value: &OnionEntryGuardState,
            ) -> rings_core::storage::Result<()> {
                if self
                    .gate_first_put
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    self.put_entered.notify_waiters();
                    self.put_release.notified().await;
                }
                self.inner.put(key, value).await
            }

            async fn get_all(
                &self,
            ) -> rings_core::storage::Result<Vec<(String, OnionEntryGuardState)>> {
                self.inner.get_all().await
            }

            async fn remove(&self, key: &str) -> rings_core::storage::Result<()> {
                self.inner.remove(key).await
            }

            async fn clear(&self) -> rings_core::storage::Result<()> {
                self.inner.clear().await
            }

            async fn count(&self) -> rings_core::storage::Result<u32> {
                self.inner.count().await
            }
        }

        let storage = std::sync::Arc::new(GatedPutStorage {
            inner: MemStorage::new(),
            put_entered: tokio::sync::Notify::new(),
            put_release: tokio::sync::Notify::new(),
            gate_first_put: std::sync::atomic::AtomicBool::new(false),
        });
        let manager = std::sync::Arc::new(OnionEntryGuards::new_with_target_count(
            Box::new(std::sync::Arc::clone(&storage)),
            1,
        ));

        let relay_a = relay()?;
        let relay_b = relay()?;
        let mut entropy = FixedEntropy::new([0]);
        let initial = manager
            .select_relay_guards_at(
                1,
                std::slice::from_ref(&relay_a),
                &[],
                10_000,
                &mut entropy,
                |_| true,
            )
            .await?;
        assert_eq!(initial.dids, BTreeSet::from([relay_a.did]));

        // Pause `evict_guard` mid-RMW right before `storage.put` completes, then launch a
        // concurrent `select_relay_guards_at`: `storage_gate` must serialize the selection behind
        // the eviction so `relay_a` is not resurrected from a stale `storage.get`.
        storage
            .gate_first_put
            .store(true, std::sync::atomic::Ordering::Release);
        let entered_fut = storage.put_entered.notified();
        tokio::pin!(entered_fut);

        for attempt in 0..ENTRY_GUARD_MAX_CONSECUTIVE_TIMEOUTS - 1 {
            assert!(
                !manager
                    .record_route_outcome(1, relay_a.did, true, 11_000 + u128::from(attempt))
                    .await?
            );
        }

        let evict_fut = manager.record_route_outcome(1, relay_a.did, true, 12_000);
        let relays = [relay_a, relay_b.clone()];
        let mut select_entropy = FixedEntropy::new([0]);
        let select_fut =
            manager.select_relay_guards_at(1, &relays, &[], 12_001, &mut select_entropy, |_| true);
        let coordinator = async {
            entered_fut.await;
            tokio::task::yield_now().await;
            storage.put_release.notify_waiters();
        };
        let (evicted, selected, ()) = futures::join!(evict_fut, select_fut, coordinator);

        assert!(evicted?);
        assert_eq!(selected?.dids, BTreeSet::from([relay_b.did]));

        // Also verify `record_route_outcome(timed_out = false)` serializes behind an in-flight
        // eviction on `relay_b`, so the newer success clears cooldown cleanly after eviction
        // completes rather than racing before `evict_guard_locked` touches storage.
        storage
            .gate_first_put
            .store(true, std::sync::atomic::Ordering::Release);
        let entered_b = storage.put_entered.notified();
        tokio::pin!(entered_b);
        for attempt in 0..ENTRY_GUARD_MAX_CONSECUTIVE_TIMEOUTS - 1 {
            assert!(
                !manager
                    .record_route_outcome(1, relay_b.did, true, 13_000 + u128::from(attempt))
                    .await?
            );
        }
        let evict_b = manager.record_route_outcome(1, relay_b.did, true, 14_000);
        let succeed_b = manager.record_route_outcome(1, relay_b.did, false, 14_001);
        let release_b = async {
            entered_b.await;
            tokio::task::yield_now().await;
            storage.put_release.notify_waiters();
        };
        let (evicted_b, succeeded_b, ()) = futures::join!(evict_b, succeed_b, release_b);
        assert!(evicted_b?);
        assert!(!succeeded_b?);
        // Because `succeed_b` serialized after `evict_b`, `relay_b`'s cooldown was cleared and it
        // is immediately eligible again on the next selection.
        let mut reselect_entropy = FixedEntropy::new([1]);
        let reselected = manager
            .select_relay_guards_at(1, &relays, &[], 14_002, &mut reselect_entropy, |_| true)
            .await?;
        assert_eq!(reselected.dids, BTreeSet::from([relay_b.did]));
        Ok(())
    }
}
