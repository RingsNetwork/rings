use async_trait::async_trait;
use rings_transport::core::transport::MAX_CHANNEL_MESSAGE_SIZE;
use serde::Serialize;

use super::StorageSyncDestination;
use super::StorageSyncPurpose;
use super::StorageSyncTarget;
use crate::consts::MAX_PAYLOAD_ENVELOPE_OVERHEAD;
use crate::dht::chord::PeerRing;
use crate::dht::chord::PeerRingAction;
use crate::dht::entry::Entry;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::relay_holder::relay_carrier_offer;
use crate::dht::ChordStorageSync;
use crate::dht::Did;
use crate::dht::StorageKey;
use crate::error::Error;
use crate::error::Result;
use crate::message::types::EntrySync;
use crate::message::types::EntrySyncPush;
use crate::message::types::Message;

/// Maximum wire budget for one `SyncEntriesWithSuccessor` hand-off batch (`48 KiB`).
///
/// Three quarters of [`MAX_CHANNEL_MESSAGE_SIZE`] (`64 KiB`), leaving `> 23 KiB` of entry payload
/// headroom above [`MAX_PAYLOAD_ENVELOPE_OVERHEAD`] while staying below one WebRTC data-channel
/// frame so storage anti-entropy cannot monopolize the chunk sender.
pub(crate) const SYNC_BATCH_MAX_BYTES: usize = MAX_CHANNEL_MESSAGE_SIZE * 3 / 4;

/// The envelope a batch is sent whole in (`LinkFrame` payload envelope, zero outer transport wrapper).
const SYNC_BATCH_ENVELOPE_HEADROOM_BYTES: usize = MAX_PAYLOAD_ENVELOPE_OVERHEAD;

/// Return the serialized wire size of `value` in bytes.
fn serialized_wire_size<T: Serialize>(value: &T) -> Result<usize> {
    let bytes = rings_codec::serialized_size(value).map_err(Error::CodecSerialize)?;
    usize::try_from(bytes).map_err(|_| Error::MessageSizeOverflow)
}

/// Checked addition of two wire byte sizes, returning [`Error::MessageSizeOverflow`] on overflow.
fn add_wire_cost(total: usize, next: usize) -> Result<usize> {
    total.checked_add(next).ok_or(Error::MessageSizeOverflow)
}

/// Return the fixed envelope and empty-message wire byte overhead of an `EntrySync::Push` batch
/// for `purpose` (accounting for `DeltaRepair`'s digests and request correlation ID, #1467).
fn sync_entries_fixed_wire_cost(purpose: StorageSyncPurpose) -> Result<usize> {
    let empty_message = Message::EntrySync(EntrySync::Push(EntrySyncPush {
        purpose,
        destination: StorageSyncDestination::PhysicalOwner(Did::from(0u32)),
        data: Vec::new(),
    }));
    add_wire_cost(
        serialized_wire_size(&empty_message)?,
        SYNC_BATCH_ENVELOPE_HEADROOM_BYTES,
    )
}

/// Return the serialized wire byte cost of one [`PlacedEntry`].
fn placed_entry_wire_cost(placed: &PlacedEntry) -> Result<usize> {
    serialized_wire_size(placed)
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
pub(super) fn sync_entries_batch_wire_cost(data: &[PlacedEntry]) -> Result<usize> {
    sync_entries_batch_wire_cost_for(StorageSyncPurpose::OwnershipHandoff, data)
}

#[cfg(all(test, not(all(feature = "wasm", target_family = "wasm"))))]
pub(super) fn sync_entries_batch_wire_cost_for(
    purpose: StorageSyncPurpose,
    data: &[PlacedEntry],
) -> Result<usize> {
    let mut cost = sync_entries_fixed_wire_cost(purpose)?;
    for placed in data {
        cost = add_wire_cost(cost, placed_entry_wire_cost(placed)?)?;
    }
    Ok(cost)
}

/// Partition `data` into ordered batches whose serialized wire cost fits within `max_batch_bytes`.
pub(super) fn sync_entries_batches(
    purpose: StorageSyncPurpose,
    data: Vec<PlacedEntry>,
    max_batch_bytes: usize,
) -> Result<Vec<Vec<PlacedEntry>>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let fixed_cost = sync_entries_fixed_wire_cost(purpose)?;
    let mut current_cost = fixed_cost;

    // Pre: `data` is the migrating set M produced from local storage.
    // Post Coverage: concatenating all returned batches yields exactly M in
    // the same order; no PlacedEntry is duplicated or dropped.
    // Post Budget: every non-singleton batch, and every singleton whose own
    // cost fits, has sync_entries_batch_wire_cost(batch) <= max_batch_bytes.
    // Post Atomicity: each PlacedEntry is moved as a whole; no entry is split
    // across batches.
    // Post Progress: if one PlacedEntry exceeds max_batch_bytes by itself, it
    // is emitted as a one-entry batch so the chunk layer can still frame it.
    for placed in data {
        let placed_cost = placed_entry_wire_cost(&placed)?;
        let candidate_cost = add_wire_cost(current_cost, placed_cost)?;
        if current.is_empty() {
            current.push(placed);
            current_cost = candidate_cost;
            continue;
        }

        if candidate_cost <= max_batch_bytes {
            current.push(placed);
            current_cost = candidate_cost;
        } else {
            batches.push(current);
            current = vec![placed];
            current_cost = add_wire_cost(fixed_cost, placed_cost)?;
        }
    }

    if !current.is_empty() {
        batches.push(current);
    }

    Ok(batches)
}

#[cfg_attr(all(feature = "wasm", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "wasm", target_family = "wasm")), async_trait)]
impl ChordStorageSync<PeerRingAction> for PeerRing {
    /// When the successor of a node is updated, it needs to check if there are
    /// `Entry`s that are no longer between current node and `new_successor`,
    /// and copy them to the new successor.
    async fn sync_entries_with_successor(&self, new_successor: Did) -> Result<PeerRingAction> {
        let now_ms = self.read_epoch_ms();
        let all_items = self.live_storage_entries(now_ms).await?;
        // Relay inboxes go to their holder in every storage mode (see `dht::relay_holder`);
        // data topics follow the configured mode.
        let (relay, data): (Vec<_>, Vec<_>) = all_items
            .into_iter()
            .partition(|(_, entry)| entry.kind.is_relay_inbox());
        let mut actions = vec![self.hand_off_relay_carriers(relay)?];
        actions.push(if self.storage_virtual_nodes_enabled()? {
            self.copy_entries_to_observed_virtual_storage_owners(data)?
        } else {
            self.hand_off_beyond(new_successor, data)?
        });
        Ok(actions.into())
    }

    async fn acknowledge_synced_entries(&self, acks: &[SyncedEntryAck]) -> Result<PeerRingAction> {
        // Pre S2': each ack in acks is contained in a
        // SyncEntriesWithSuccessorReport sent only after the receiver persisted
        // SyncedEntryAck { key, entry } at key.
        // Post S2': a local key is removed only if
        // retire_now(canonical(local_before[key])) == retire_now(canonical(ack.entry)),
        // with retire_now = Entry::retired_at at this node's clock (an element or
        // remove that crossed its horizon since the copy is not a newer write). If the
        // projected local value differs, the local value is preserved and will be
        // offered again by a later sync_entries_with_successor transition.
        // Preservation #614: a write racing between copy and ack is still live at this
        // clock, so it changes the projected local value, confirms_local_value is false,
        // and delete is skipped.
        let now_ms = self.read_epoch_ms();
        for ack in acks {
            let key = StorageKey::new(ack.entry.kind, ack.key);
            self.remove_storage_entry_confirmed_by(key, now_ms, ack)
                .await?;
        }

        Ok(PeerRingAction::None)
    }
}

impl PeerRing {
    /// Offer the items of `items` placed beyond `(self, new_successor]` to `new_successor` as
    /// an ownership hand-off.
    ///
    /// Pre: new_successor is the current successor head, whichever input
    /// moved it. The storage repair pass runs this, so a delivery deferred
    /// or lost before the head admitted this node is offered again.
    /// Post S1: forall key in local_before, local_after[key] =
    /// local_before[key]; this transition emits join deliveries only.
    /// Post S2(copy): every emitted PlacedEntry keeps the exact local
    /// placement key, so an eventual ack names the key whose durable copy was
    /// reported by the receiver.
    /// Preservation #611/#614: sync hand-off is join-before-ack-before-local
    /// cleanup. acknowledge_synced_entries is the only value-dependent local
    /// cleanup transition and does not define storage convergence; retention
    /// expiry retires values independently of their content.
    fn hand_off_beyond(
        &self,
        new_successor: Did,
        items: Vec<(StorageKey, Entry)>,
    ) -> Result<PeerRingAction> {
        let mut data = Vec::new();
        for (key, entry) in items {
            if self.placed_beyond(key.placement(), new_successor) {
                let incarnation = self.observe_storage_handoff_incarnation(key)?;
                data.push(
                    PlacedEntry::new(key.placement(), entry).with_custody_incarnation(incarnation),
                );
            }
        }

        // The wire batching happens once, in
        // `PeerRingAction::coalesced_storage_sync_deliveries`.
        Ok(match data.is_empty() {
            true => PeerRingAction::None,
            false => PeerRingAction::sync_entries_for_handoff(
                StorageSyncDestination::PhysicalOwner(new_successor),
                data,
            ),
        })
    }

    /// Hand every relay carrier of `items` this node keeps as no member to the nodes
    /// `relay_carrier_offer` names (`Law (Chain repair)`): to the members, onward to a new head
    /// or past a storage-less run, back to a previous holder that joined behind this node, or to
    /// the holder the key's owner named (`Law (Owner places)`). A carrier with no target stays
    /// here and is offered again on a later pass; a member's carriers are repaired by chain
    /// repair instead, one offer per neighbour.
    ///
    /// Post S1/S2(copy): as [`Self::hand_off_beyond`]: nothing is removed here, and every
    /// emitted `PlacedEntry` keeps its exact local placement key; only a hand-off's report can
    /// remove the local copy, once a member holds it.
    fn hand_off_relay_carriers(&self, items: Vec<(StorageKey, Entry)>) -> Result<PeerRingAction> {
        let segment = self.relay_segment()?;
        self.hand_off_relay_carriers_with_segment(items, &segment, &[])
    }

    /// Every live relay-inbox carrier stored on this node at `now_ms`.
    pub(crate) async fn get_relay(&self, now_ms: u128) -> Result<Vec<(StorageKey, Entry)>> {
        Ok(self
            .live_storage_entries(now_ms)
            .await?
            .into_iter()
            .filter(|(_, entry)| entry.kind.is_relay_inbox())
            .collect())
    }

    /// Invokes `then` when this node holds at least one live relay-inbox carrier at `now_ms`,
    /// returning [`PeerRingAction::None`] when none are stored.
    async fn with_non_empty_relay_and_then(
        &self,
        now_ms: u128,
        then: impl FnOnce(Vec<(StorageKey, Entry)>) -> Result<PeerRingAction>,
    ) -> Result<PeerRingAction> {
        let relay = self.get_relay(now_ms).await?;
        match relay.is_empty() {
            true => Ok(PeerRingAction::None),
            false => then(relay),
        }
    }

    /// Offer every live relay carrier this node keeps as an ownership hand-off before leaving
    /// (#1057), computing membership under a view where this node holds no relay mail.
    pub(crate) async fn hand_off_relay_carriers_for_leave(&self) -> Result<PeerRingAction> {
        self.with_non_empty_relay_and_then(self.read_epoch_ms(), |relay| {
            let segment = self.relay_segment_for_leave()?;
            let (previous, next) = self.relay_chain_neighbours()?;
            let fallback = next
                .into_iter()
                .chain(previous)
                .filter(|&peer| peer != self.did)
                .collect::<Vec<_>>();
            self.hand_off_relay_carriers_with_segment(relay, &segment, &fallback)
        })
        .await
    }

    /// Emit ownership-handoff sync actions for relay carriers no longer held by this node under `segment`.
    fn hand_off_relay_carriers_with_segment(
        &self,
        items: Vec<(StorageKey, Entry)>,
        segment: &crate::dht::relay_holder::RelaySegment,
        fallback_targets: &[Did],
    ) -> Result<PeerRingAction> {
        let hints = self.relay_holder_hints()?;
        let mut actions = Vec::new();
        for (key, entry) in items {
            let named = hints.get(&key.placement()).copied();
            // A member's copies go through chain repair, one offer per neighbour (`Law
            // (Chain repair)`); a keeper that is no member hands its carrier off here.
            let targets = relay_carrier_offer(
                segment,
                key.placement(),
                self.did,
                named,
                self.relay_replicas(),
            )
            .into_handoff_targets(fallback_targets);
            if targets.is_empty() {
                continue;
            }
            let incarnation = self.observe_storage_handoff_incarnation(key)?;
            for target in targets {
                actions.push(PeerRingAction::sync_entries_for_handoff(
                    StorageSyncDestination::PhysicalOwner(target),
                    vec![PlacedEntry::new(key.placement(), entry.clone())
                        .with_custody_incarnation(incarnation)],
                ));
            }
        }
        Ok(actions.into())
    }

    /// `key ∉ (self, head]`: the placement lies beyond this node's interval up to `head`, so
    /// `head` (or a node past it) owns it now.
    fn placed_beyond(&self, key: Did, head: Did) -> bool {
        Did::cmp_from_observer(self.did, key, head) == std::cmp::Ordering::Greater
    }

    /// Emit additive anti-entropy repair copies for entries whose observed virtual-node owner is remote.
    fn copy_entries_to_observed_virtual_storage_owners(
        &self,
        all_items: Vec<(StorageKey, Entry)>,
    ) -> Result<PeerRingAction> {
        // Pre: storage virtual nodes are enabled.
        // Model: storage_sync_target computes ownership under this node's
        // authenticated local topology view, not a globally complete membership
        // relation.
        // Post S1: local entries are retained without action; entries whose
        // observed virtual owner is remote are emitted as additive anti-entropy
        // copies to that physical owner.
        // Preservation S1'': this transition cannot create a delete-capable
        // report. Only non-virtual physical handoff has an ownership proof
        // strong enough to permit source cleanup.
        // The coalescer groups these per-entry copies by destination and batches them.
        let mut actions = Vec::new();
        for (key, entry) in all_items {
            if let StorageSyncTarget::Remote(target) = self.storage_sync_target(key.placement())? {
                actions.push(PeerRingAction::sync_entries_for_repair(target, vec![
                    PlacedEntry::new(key.placement(), entry),
                ]));
            }
        }
        Ok(actions.into())
    }
}
