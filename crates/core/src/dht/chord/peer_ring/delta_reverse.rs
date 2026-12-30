#![deny(missing_docs)]

//! Bounded, epoch-correlated snapshot helper for answering inbound
//! [`EntrySync::DeltaReverseOffer`](crate::message::types::EntrySync::DeltaReverseOffer) (#1467).

use std::collections::BTreeMap;

use super::PeerRing;
use super::PeerTransitionGuard;
use crate::dht::chord::storage::StorageKey;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

impl PeerRing {
    /// Snapshot only the authorized, clock-fenced `EntryKind::Data` placements for answering an
    /// inbound [`EntrySync::DeltaReverseOffer`](crate::message::types::EntrySync::DeltaReverseOffer)
    /// from connected `peer` (#1467).
    ///
    /// Security & scaling invariants:
    /// - Correlates each requested key against an active outstanding divergent pull for `peer` at
    ///   its current topology epoch, rejecting unsolicited reverse offers without allocating epochs,
    ///   augmenting topology, or reading storage.
    /// - Fences storage reads through [`Self::read_epoch_ms_for`] against wall-clock rollback.
    /// - Reads only the authorized `<= 32` requested placement keys instead of scanning the store.
    pub(crate) async fn snapshot_for_delta_reverse_offer(
        &self,
        peer: Did,
        requested_keys: &[Did],
        redundancy: u16,
        pre_connection_guard: &PeerTransitionGuard,
        now_ms: u128,
    ) -> Result<Option<(BTreeMap<Did, Entry>, StorageTargetSnapshot, u64)>> {
        if peer == self.did
            || redundancy <= 1
            || requested_keys.is_empty()
            || pre_connection_guard.is_invalidated()
        {
            return Ok(None);
        }
        let sample = self.cooldown_clock_reading(now_ms);
        let (owner_epoch, authorized_keys) = {
            let mut cooldowns = self
                .reconcile_cooldowns
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            let Some(epoch) = cooldowns.active_peer_epoch(peer) else {
                return Ok(None);
            };
            let keys: Vec<Did> = requested_keys
                .iter()
                .copied()
                .filter(|&key| cooldowns.is_divergent_pull_cooled_down(peer, key, None, sample))
                .collect();
            (epoch, keys)
        };
        if authorized_keys.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let read_now_ms = self.read_epoch_ms_for(now_ms);
        let mut by_placement = BTreeMap::new();
        for key in authorized_keys {
            if pre_connection_guard.is_invalidated() {
                return Ok(None);
            }
            if let Some(entry) = self
                .live_storage_entry(StorageKey::new(EntryKind::Data, key), read_now_ms)
                .await?
            {
                if entry.is_syncable_data_carrier() {
                    by_placement.insert(key, entry);
                }
            }
        }
        if by_placement.is_empty() || pre_connection_guard.is_invalidated() {
            return Ok(None);
        }
        let snapshot = self.storage_target_snapshot()?;
        let effective = if !snapshot.knows_vnode_owner(peer) {
            snapshot.with_vnode_peer(peer)
        } else {
            snapshot
        };
        Ok(Some((by_placement, effective, owner_epoch)))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::delegation::DelegateeKey;
    use crate::dht::entry::EntryOperation;
    use crate::ecc::SecretKey;
    use crate::message::MessageSigner;

    const TEST_NET: u32 = 1;
    const BASE_MS: u128 = 1_700_000_000_000;

    fn signed_data_entry(topic: &str, payload: &[u8], now_ms: u128) -> Result<Entry> {
        let seckey = SecretKey::random();
        let actor: Did = seckey.address().into();
        let delegatee = DelegateeKey::new_with_seckey_at(&seckey, u64::MAX / 2, 0)?;
        let raw = Entry::new(
            Entry::gen_did(topic)?,
            vec![Bytes::copy_from_slice(payload)],
            EntryKind::Data,
        );
        let op = EntryOperation::Extend(raw)
            .stamped(now_ms, actor)?
            .with_author_proofs(actor, MessageSigner::new(&delegatee, TEST_NET), now_ms)?;
        match op {
            EntryOperation::Extend(entry) => Ok(entry),
            _ => unreachable!("extend stays extend"),
        }
    }

    #[tokio::test]
    async fn test_snapshot_for_delta_reverse_offer_rejects_unsolicited_and_fences_clock_rollback(
    ) -> Result<()> {
        let local_did = Did::from(0x10_u32);
        let peer_did = Did::from(0x20_u32);
        let ring = std::sync::Arc::new(PeerRing::new_with_storage(
            local_did,
            3,
            Box::new(crate::storage::MemStorage::new()),
        ));
        let entry = signed_data_entry("delta-reverse-auth", b"live-item", BASE_MS)?;
        let key = entry.did;
        let expires_at_ms = entry.expires_at_ms.expect("stamped entry has expiry");
        let admitted = entry.validate_admissible_at(BASE_MS, TEST_NET)?;
        ring.join_admitted_storage_entry(
            BASE_MS,
            key,
            admitted,
            crate::fair_admission::Principal::Local,
        )
        .await?;

        // 1. Unsolicited offer from unknown peer must be rejected with zero epoch allocation.
        let guard = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard, BASE_MS + 1_000)
            .await?
            .is_none());
        assert_eq!(ring.active_peer_topology_epoch(peer_did)?, None);

        // 2. Authorize an active divergent pull for `(peer_did, key)` at `owner_epoch`.
        let owner_epoch = ring.peer_topology_epoch(peer_did)?;
        let sample = ring.cooldown_clock_reading(BASE_MS + 1_000);
        ring.reconcile_cooldowns
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .record_divergent_pulls(peer_did, &[key], sample, owner_epoch, None);

        let guard2 = ring.watch_peer_transitions(peer_did)?;
        let snap = ring
            .snapshot_for_delta_reverse_offer(
                peer_did,
                &[key, Did::from(0x99_u32)],
                3,
                &guard2,
                BASE_MS + 2_000,
            )
            .await?
            .expect("authorized key must return live snapshot");
        assert_eq!(snap.0.len(), 1);
        assert!(snap.0.contains_key(&key));
        assert_eq!(snap.2, owner_epoch);

        // 3. Advance monotonic read floor past expiry, then simulate wall-clock rollback:
        //    the clock-fenced snapshot must treat the entry as expired and return None.
        let _ = ring.read_epoch_ms_for(expires_at_ms + 1_000);
        let guard3 = ring.watch_peer_transitions(peer_did)?;
        assert!(ring
            .snapshot_for_delta_reverse_offer(peer_did, &[key], 3, &guard3, BASE_MS + 2_000)
            .await?
            .is_none());
        Ok(())
    }
}
