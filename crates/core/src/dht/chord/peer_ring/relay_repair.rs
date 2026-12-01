//! Unified Rateless IBLT (`RIBLT`) anti-entropy reconciliation on [`PeerRing`] (#777, #1381).
//!
//! Unifies two storage anti-entropy domains over one rateless sketch state machine:
//! - [`ReconcileScope::RelayChain`]: reconciles `EntryKind::RelayMessage` carriers whose chain
//!   pairs `self` and `peer` as adjacent chain members (`p₁`, `n₁`).
//! - [`ReconcileScope::AffineStorage`]: reconciles `EntryKind::Data` placements owned by a
//!   connected physical peer with whom `self` shares an affine replica set, skipping full
//!   [`crate::message::EntrySync::Push`] payload transfers when replicas match (`|Δ| = 0`).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use super::PeerRing;
use crate::algebra::riblt::MAX_RIBLT_TOTAL_SYMBOLS;
use crate::algebra::CodedSymbol;
use crate::algebra::DecodeOutcome;
use crate::algebra::ReconcileItem;
use crate::algebra::RibltDecoder;
use crate::algebra::RibltEncoder;
use crate::algebra::SetFingerprint;
use crate::algebra::Zero;
use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::PlacedEntry;
use crate::dht::storage::coalesce_by_key;
use crate::dht::storage::StorageSyncTarget;
use crate::dht::storage::StorageTargetSnapshot;
use crate::dht::Did;
use crate::dht::PeerRingAction;
use crate::dht::StorageKey;
use crate::dht::StorageSyncDestination;
use crate::error::Error;
use crate::error::Result;
use crate::fair_admission::Principal;
use crate::message::EntryReconcileRequest;
use crate::message::EntryReconcileSketch;
use crate::message::ReconcileContinuation;
use crate::message::ReconcilePayload;
use crate::message::ReconcileScope;
use crate::message::INITIAL_RECONCILE_SYMBOLS;
use crate::message::MAX_RECONCILE_FALLBACK_ITEMS;
use crate::message::MAX_RECONCILE_WANTED_KEYS;
use crate::message::MAX_RECONCILE_WINDOW_SYMBOLS;

/// Maximum concurrent multi-round reconciliation decoder sessions retained per [`PeerRing`].
const MAX_RECONCILE_SESSIONS: usize = 64;

/// Active multi-round rateless decoder pinned to a specific remote [`SetFingerprint`].
#[derive(Clone, Debug)]
struct ActiveDecoder {
    /// Remote set fingerprint announced in round 0.
    remote_fingerprint: SetFingerprint,
    /// Stateful peeling decoder accumulating contiguous symbol windows.
    decoder: RibltDecoder,
}

/// Bounded FIFO cache of multi-round RIBLT decoder states keyed by `(peer, scope)`.
#[derive(Debug, Default)]
pub(super) struct ReconcileSessions {
    /// Active decoder map keyed by `(peer, scope)`.
    entries: BTreeMap<(Did, ReconcileScope), ActiveDecoder>,
    /// Insertion-order queue used to evict the oldest session at [`MAX_RECONCILE_SESSIONS`].
    order: VecDeque<(Did, ReconcileScope)>,
}

impl ReconcileSessions {
    /// Drop all active reconciliation sessions associated with `peer`.
    pub(super) fn remove_peer(&mut self, peer: Did) {
        for scope in [ReconcileScope::AffineStorage, ReconcileScope::RelayChain] {
            self.remove(&(peer, scope));
        }
    }

    /// Remove the active decoder session for `key`, if present.
    fn remove(&mut self, key: &(Did, ReconcileScope)) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    /// Inspect `(local_fingerprint, symbols_ingested)` when an active session matches `remote_fingerprint`.
    fn peek_ingested(
        &self,
        key: &(Did, ReconcileScope),
        remote_fingerprint: SetFingerprint,
    ) -> Option<(SetFingerprint, u32)> {
        self.entries
            .get(key)
            .filter(|s| s.remote_fingerprint == remote_fingerprint)
            .map(|s| (s.decoder.local_fingerprint(), s.decoder.symbols_ingested()))
    }

    /// Remove and return the active decoder for `key` iff its `remote_fingerprint` matches.
    fn take_matching(
        &mut self,
        key: &(Did, ReconcileScope),
        remote_fingerprint: SetFingerprint,
    ) -> Option<RibltDecoder> {
        let matched = self
            .entries
            .get(key)
            .is_some_and(|s| s.remote_fingerprint == remote_fingerprint);
        if matched {
            self.order.retain(|existing| existing != key);
            self.entries.remove(key).map(|s| s.decoder)
        } else {
            self.remove(key);
            None
        }
    }

    /// Store `decoder` under `key`, evicting the oldest session if at [`MAX_RECONCILE_SESSIONS`].
    fn put(
        &mut self,
        key: (Did, ReconcileScope),
        remote_fingerprint: SetFingerprint,
        decoder: RibltDecoder,
    ) {
        self.remove(&key);
        while self.entries.len() >= MAX_RECONCILE_SESSIONS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key);
        self.entries.insert(key, ActiveDecoder {
            remote_fingerprint,
            decoder,
        });
    }
}

/// Canonicalize items to at most one [`ReconcileItem`] per placement `key: Did` (protecting
/// `SetFingerprint` and `FallbackItems` strict key ordering against affine coset collisions).
fn unique_items_by_key(items: impl IntoIterator<Item = ReconcileItem>) -> Vec<ReconcileItem> {
    let mut by_key = BTreeMap::<Did, ReconcileItem>::new();
    for item in items {
        by_key
            .entry(item.key)
            .and_modify(|cur| {
                if item.digest > cur.digest {
                    *cur = item;
                }
            })
            .or_insert(item);
    }
    by_key.into_values().collect()
}

/// Build the initial round-0 [`EntryReconcileSketch`] for `scope` over `items`.
pub(crate) fn build_initial_reconcile_sketch(
    scope: ReconcileScope,
    items: impl IntoIterator<Item = ReconcileItem>,
) -> EntryReconcileSketch {
    let mut encoder = RibltEncoder::from_items(unique_items_by_key(items));
    let fingerprint = encoder.fingerprint();
    let count = if encoder.is_empty() {
        0
    } else {
        INITIAL_RECONCILE_SYMBOLS
    };
    EntryReconcileSketch {
        scope,
        fingerprint,
        payload: ReconcilePayload::Symbols {
            start_index: 0,
            symbols: encoder.produce_window(0, count),
        },
    }
}

/// Choose the next [`ReconcileContinuation`] window size after stalling at `symbols_ingested`.
fn next_continuation(symbols_ingested: u32) -> ReconcileContinuation {
    /// Minimum symbol batch requested after round 0 stalls.
    const MIN_GROWTH_WINDOW: usize = 16;
    const _: () = assert!(MIN_GROWTH_WINDOW <= MAX_RECONCILE_WINDOW_SYMBOLS);
    let ingested_usize = usize::try_from(symbols_ingested).unwrap_or(MAX_RIBLT_TOTAL_SYMBOLS);
    if ingested_usize >= MAX_RIBLT_TOTAL_SYMBOLS {
        return ReconcileContinuation::FallbackItems { after: None };
    }
    let remaining = MAX_RIBLT_TOTAL_SYMBOLS - ingested_usize;
    let grown = ingested_usize
        .saturating_mul(3)
        .clamp(MIN_GROWTH_WINDOW, MAX_RECONCILE_WINDOW_SYMBOLS)
        .min(remaining);
    match u16::try_from(grown) {
        Ok(count) if count > 0 => ReconcileContinuation::MoreSymbols {
            next_index: symbols_ingested,
            count,
        },
        _ => ReconcileContinuation::FallbackItems { after: None },
    }
}

/// Return whether `err` from a local self-placement join should skip only that slot rather than
/// aborting the entire storage republication pass.
const fn is_skippable_local_republish_error(err: &Error) -> bool {
    matches!(
        err,
        Error::InvalidMessage(_)
            | Error::EntryTombstonesExceedMax { .. }
            | Error::RemovalCapacityExhausted { .. }
            | Error::DataEntryWriteUnauthorized
    )
}

impl PeerRing {
    /// Drop all active RIBLT reconciliation sessions for `peer`.
    pub(super) fn clear_reconcile_sessions_for_peer(&self, peer: Did) -> Result<()> {
        self.reconcile_sessions
            .lock()
            .map_err(|_| Error::LockPoisoned)?
            .remove_peer(peer);
        Ok(())
    }

    /// Return whether `peer` is an authorized topology partner for `scope`.
    fn permits_reconcile_peer(
        &self,
        peer: Did,
        scope: ReconcileScope,
        redundancy: u16,
        snapshot: Option<&StorageTargetSnapshot>,
    ) -> Result<bool> {
        if peer == self.did {
            return Ok(false);
        }
        match scope {
            ReconcileScope::RelayChain => {
                let (prev, next) = self.relay_chain_neighbours()?;
                Ok(prev == Some(peer) || next == Some(peer))
            }
            ReconcileScope::AffineStorage => {
                Ok(redundancy > 1 && snapshot.is_some_and(|s| s.knows_vnode_owner(peer)))
            }
        }
    }

    /// Read all live `RelayMessage` carriers indexed by placement [`Did`].
    async fn live_relay_carriers(&self, now_ms: u128) -> Result<BTreeMap<Did, Entry>> {
        Ok(self
            .live_storage_entries_of_kind(EntryKind::RelayMessage, now_ms)
            .await?
            .into_iter()
            .map(|(key, entry)| (key.placement(), entry))
            .collect())
    }

    /// Read all live `Data` entries both by placement key and coalesced by `(kind, did)`.
    async fn live_data_by_placement_and_coalesced(
        &self,
        now_ms: u128,
    ) -> Result<(BTreeMap<Did, Entry>, Vec<Entry>)> {
        let mut by_placement = BTreeMap::new();
        for (key, entry) in self
            .live_storage_entries_of_kind(EntryKind::Data, now_ms)
            .await?
        {
            by_placement.insert(key.placement(), entry);
        }
        let coalesced = coalesce_by_key(
            by_placement.values().cloned(),
            |entry| (entry.kind, entry.did),
            Entry::join,
        )?;
        Ok((by_placement, coalesced))
    }

    /// The offers of one relay chain repair pass (`Law (Chain repair)`).
    pub(crate) async fn relay_repair_offers(
        &self,
        now_ms: u128,
    ) -> Result<BTreeMap<Did, Vec<ReconcileItem>>> {
        let mut offers: BTreeMap<Did, Vec<ReconcileItem>> = BTreeMap::new();
        for (key, carrier) in self.live_relay_carriers(now_ms).await? {
            let Some(position) = self.relay_chain_position(key)? else {
                continue;
            };
            let item = ReconcileItem::of_entry(key, &carrier)?;
            let next = self.relay_chain_next(key, position)?;
            for neighbour in position.previous.into_iter().chain(next) {
                offers.entry(neighbour).or_default().push(item);
            }
        }
        Ok(offers)
    }

    /// Partition periodic `Data` storage republication under one atomic topology snapshot.
    pub(crate) async fn plan_storage_republish(
        &self,
        redundancy: u16,
        connected_peers: &BTreeSet<Did>,
        now_ms: u128,
    ) -> Result<(PeerRingAction, BTreeMap<Did, Vec<ReconcileItem>>)> {
        if redundancy <= 1 {
            return Ok((PeerRingAction::None, BTreeMap::new()));
        }
        let snapshot = self.storage_target_snapshot()?;
        let (by_placement, entries) = self.live_data_by_placement_and_coalesced(now_ms).await?;
        let mut actions = Vec::new();
        let mut sketches: BTreeMap<Did, BTreeMap<Did, ReconcileItem>> = BTreeMap::new();

        for entry in entries {
            if entry.kind.replication(redundancy) <= 1 {
                continue;
            }
            let placements = entry.did.rotate_affine(redundancy)?;
            let mut targets = Vec::with_capacity(placements.len());
            let mut owns_local = false;
            for &placement_key in &placements {
                let target = snapshot.target_for(placement_key);
                if matches!(target, StorageSyncTarget::Local) {
                    owns_local = true;
                }
                targets.push((placement_key, target));
            }
            for (placement_key, target) in targets {
                match target {
                    StorageSyncTarget::Local => {
                        if by_placement
                            .get(&placement_key)
                            .is_some_and(|existing| existing.did != entry.did)
                        {
                            continue;
                        }
                        if let Err(err) = self
                            .join_admitted_storage_entry(
                                now_ms,
                                placement_key,
                                AdmittedEntry::stored(entry.clone()),
                                Principal::Local,
                            )
                            .await
                        {
                            if !is_skippable_local_republish_error(&err) {
                                return Err(err);
                            }
                        }
                    }
                    StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(peer))
                        if owns_local && connected_peers.contains(&peer) =>
                    {
                        let item = ReconcileItem::of_entry(placement_key, &entry)?;
                        sketches
                            .entry(peer)
                            .or_default()
                            .entry(placement_key)
                            .and_modify(|cur| {
                                if item.digest > cur.digest {
                                    *cur = item;
                                }
                            })
                            .or_insert(item);
                    }
                    StorageSyncTarget::Remote(destination) => {
                        actions.push(PeerRingAction::sync_entries_for_repair(destination, vec![
                            PlacedEntry::new(placement_key, entry.clone()),
                        ]));
                    }
                }
            }
        }
        let flat = sketches
            .into_iter()
            .map(|(peer, map)| (peer, map.into_values().collect()))
            .collect();
        Ok((PeerRingAction::from(actions), flat))
    }

    /// Build the receiver's local `(key, digest)` set corresponding to `peer`'s offer in `scope`.
    async fn local_reconcile_items_for_peer(
        &self,
        peer: Did,
        scope: ReconcileScope,
        redundancy: u16,
        snapshot: Option<&StorageTargetSnapshot>,
        now_ms: u128,
    ) -> Result<Vec<ReconcileItem>> {
        match scope {
            ReconcileScope::RelayChain => Ok(unique_items_by_key(
                self.relay_repair_offers(now_ms)
                    .await?
                    .remove(&peer)
                    .unwrap_or_default(),
            )),
            ReconcileScope::AffineStorage => {
                let Some(snapshot) = snapshot.filter(|_| redundancy > 1) else {
                    return Ok(Vec::new());
                };
                let (by_placement, coalesced) =
                    self.live_data_by_placement_and_coalesced(now_ms).await?;
                let mut items = Vec::new();
                for entry in coalesced {
                    if entry.kind.replication(redundancy) <= 1 {
                        continue;
                    }
                    let placements = entry.did.rotate_affine(redundancy)?;
                    let shares_with_peer = placements.iter().any(|&k| {
                        snapshot.target_for(k)
                            == StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(
                                peer,
                            ))
                    });
                    if !shares_with_peer {
                        continue;
                    }
                    for &placement_key in &placements {
                        if snapshot.target_for(placement_key) == StorageSyncTarget::Local {
                            if let Some(held_at_slot) = by_placement.get(&placement_key) {
                                items.push(ReconcileItem::of_entry(placement_key, held_at_slot)?);
                            }
                        }
                    }
                }
                Ok(unique_items_by_key(items))
            }
        }
    }

    /// Filter decoded remote items to bounded keys locally owned/admitted and absent or divergent.
    async fn filter_wanted_remote_items<'a>(
        &self,
        sender: Did,
        scope: ReconcileScope,
        redundancy: u16,
        snapshot: Option<&StorageTargetSnapshot>,
        candidates: impl IntoIterator<Item = &'a ReconcileItem>,
        now_ms: u128,
    ) -> Result<Vec<Did>> {
        let mut wanted = BTreeSet::new();
        for candidate in candidates {
            if wanted.len() >= MAX_RECONCILE_WANTED_KEYS {
                break;
            }
            let entry_kind = match scope {
                ReconcileScope::RelayChain => {
                    if !self.admits_relay_copy(candidate.key, sender)? {
                        continue;
                    }
                    EntryKind::RelayMessage
                }
                ReconcileScope::AffineStorage => {
                    let accepts_local = redundancy > 1
                        && snapshot.is_some_and(|s| {
                            s.target_for(candidate.key) == StorageSyncTarget::Local
                        });
                    if !accepts_local {
                        continue;
                    }
                    EntryKind::Data
                }
            };
            let held = self
                .live_storage_entry(StorageKey::new(entry_kind, candidate.key), now_ms)
                .await?;
            let same = match held {
                Some(entry) => ReconcileItem::of_entry(candidate.key, &entry)? == *candidate,
                None => false,
            };
            if !same {
                wanted.insert(candidate.key);
            }
        }
        Ok(wanted.into_iter().collect())
    }

    /// Ingest a contiguous rateless [`CodedSymbol`] window and advance or complete the session.
    async fn ingest_symbol_window(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        snapshot: Option<&StorageTargetSnapshot>,
        window: (u32, &[CodedSymbol]),
        now_ms: u128,
    ) -> Result<Option<EntryReconcileRequest>> {
        let (start_index, symbols) = window;
        if symbols.is_empty() {
            return Err(Error::InvalidMessage(
                "non-empty RIBLT reconcile sketch must carry at least one symbol".to_owned(),
            ));
        }
        let session_key = (sender, sketch.scope);
        let mut decoder = if start_index == 0 {
            let local_items = self
                .local_reconcile_items_for_peer(sender, sketch.scope, redundancy, snapshot, now_ms)
                .await?;
            let local_fp = SetFingerprint::of_items(local_items.iter().copied());
            let mut sessions = self
                .reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            sessions.remove(&session_key);
            if local_fp == sketch.fingerprint {
                return Ok(None);
            }
            RibltDecoder::from_local_items(local_items)
        } else {
            let mut sessions = self
                .reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?;
            match sessions.peek_ingested(&session_key, sketch.fingerprint) {
                Some((local_fp, _ingested)) if local_fp == sketch.fingerprint => {
                    sessions.remove(&session_key);
                    return Ok(None);
                }
                // Idempotent duplicate window from overlapping periodic + event-driven passes.
                Some((_local_fp, ingested)) if start_index < ingested => {
                    return Ok(None);
                }
                Some((_local_fp, ingested)) if start_index > ingested => {
                    return Err(Error::InvalidMessage(format!(
                        "RIBLT symbol window start_index {start_index} jumps ahead of {ingested}"
                    )));
                }
                Some(_) => match sessions.take_matching(&session_key, sketch.fingerprint) {
                    Some(dec) => dec,
                    None => return Ok(None),
                },
                None => {
                    return Ok(Some(EntryReconcileRequest {
                        scope: sketch.scope,
                        target_fingerprint: sketch.fingerprint,
                        wanted_keys: Vec::new(),
                        continuation: ReconcileContinuation::FallbackItems { after: None },
                    }));
                }
            }
        };

        match decoder.ingest_window(start_index, symbols, sketch.fingerprint) {
            Ok(DecodeOutcome::Converged) => {
                let wanted_keys = self
                    .filter_wanted_remote_items(
                        sender,
                        sketch.scope,
                        redundancy,
                        snapshot,
                        decoder.remote_only().iter(),
                        now_ms,
                    )
                    .await?;
                Ok((!wanted_keys.is_empty()).then_some(EntryReconcileRequest {
                    scope: sketch.scope,
                    target_fingerprint: sketch.fingerprint,
                    wanted_keys,
                    continuation: ReconcileContinuation::Complete,
                }))
            }
            Ok(DecodeOutcome::Incomplete { symbols_ingested }) => {
                let continuation = next_continuation(symbols_ingested);
                if matches!(continuation, ReconcileContinuation::MoreSymbols { .. }) {
                    self.reconcile_sessions
                        .lock()
                        .map_err(|_| Error::LockPoisoned)?
                        .put(session_key, sketch.fingerprint, decoder);
                }
                Ok(Some(EntryReconcileRequest {
                    scope: sketch.scope,
                    target_fingerprint: sketch.fingerprint,
                    wanted_keys: Vec::new(),
                    continuation,
                }))
            }
            Err(_) => Ok(Some(EntryReconcileRequest {
                scope: sketch.scope,
                target_fingerprint: sketch.fingerprint,
                wanted_keys: Vec::new(),
                continuation: ReconcileContinuation::FallbackItems { after: None },
            })),
        }
    }

    /// Process an inbound [`EntryReconcileSketch`] from `sender`.
    pub(crate) async fn ingest_reconcile_sketch(
        &self,
        sender: Did,
        sketch: &EntryReconcileSketch,
        redundancy: u16,
        now_ms: u128,
    ) -> Result<Option<EntryReconcileRequest>> {
        let snapshot = matches!(sketch.scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        if !self.permits_reconcile_peer(sender, sketch.scope, redundancy, snapshot.as_ref())? {
            return Ok(None);
        }
        let session_key = (sender, sketch.scope);
        if sketch.fingerprint.is_zero() {
            self.reconcile_sessions
                .lock()
                .map_err(|_| Error::LockPoisoned)?
                .remove(&session_key);
            return Ok(None);
        }

        match &sketch.payload {
            ReconcilePayload::FallbackItems { items, has_more } => {
                if *has_more && items.is_empty() {
                    return Err(Error::InvalidMessage(
                        "empty fallback reconcile page cannot declare has_more = true".to_owned(),
                    ));
                }
                self.reconcile_sessions
                    .lock()
                    .map_err(|_| Error::LockPoisoned)?
                    .remove(&session_key);
                let local_items = self
                    .local_reconcile_items_for_peer(
                        sender,
                        sketch.scope,
                        redundancy,
                        snapshot.as_ref(),
                        now_ms,
                    )
                    .await?;
                if SetFingerprint::of_items(local_items) == sketch.fingerprint {
                    return Ok(None);
                }
                let wanted_keys = self
                    .filter_wanted_remote_items(
                        sender,
                        sketch.scope,
                        redundancy,
                        snapshot.as_ref(),
                        items.iter(),
                        now_ms,
                    )
                    .await?;
                let continuation = match (*has_more, items.last()) {
                    (true, Some(last)) => ReconcileContinuation::FallbackItems {
                        after: Some(last.key),
                    },
                    _ => ReconcileContinuation::Complete,
                };
                let should_reply = !wanted_keys.is_empty()
                    || !matches!(continuation, ReconcileContinuation::Complete);
                Ok(should_reply.then_some(EntryReconcileRequest {
                    scope: sketch.scope,
                    target_fingerprint: sketch.fingerprint,
                    wanted_keys,
                    continuation,
                }))
            }
            ReconcilePayload::Symbols {
                start_index,
                symbols,
            } => {
                self.ingest_symbol_window(
                    sender,
                    sketch,
                    redundancy,
                    snapshot.as_ref(),
                    (*start_index, symbols),
                    now_ms,
                )
                .await
            }
        }
    }

    /// Pure read-only single-scan responder helper for `AffineStorage` (zero disk writes).
    async fn read_affine_answer_for_peer(
        &self,
        requester: Did,
        redundancy: u16,
        snapshot: &StorageTargetSnapshot,
        wanted_keys: &[Did],
        need_items: bool,
        now_ms: u128,
    ) -> Result<(Vec<PlacedEntry>, Vec<ReconcileItem>)> {
        if wanted_keys.is_empty() && !need_items {
            return Ok((Vec::new(), Vec::new()));
        }
        let wanted_set: BTreeSet<Did> = wanted_keys.iter().copied().collect();
        let (_, coalesced) = self.live_data_by_placement_and_coalesced(now_ms).await?;
        let mut copies = Vec::new();
        let mut items = BTreeMap::<Did, ReconcileItem>::new();

        for entry in coalesced {
            if entry.kind.replication(redundancy) <= 1 {
                continue;
            }
            let placements = entry.did.rotate_affine(redundancy)?;
            let owns_local = placements
                .iter()
                .any(|&k| matches!(snapshot.target_for(k), StorageSyncTarget::Local));
            for placement_key in placements {
                let is_requester = snapshot.target_for(placement_key)
                    == StorageSyncTarget::Remote(StorageSyncDestination::PhysicalOwner(requester));
                if !is_requester {
                    continue;
                }
                if wanted_set.contains(&placement_key) {
                    copies.push(PlacedEntry::new(placement_key, entry.clone()));
                }
                if need_items && owns_local {
                    let item = ReconcileItem::of_entry(placement_key, &entry)?;
                    items
                        .entry(placement_key)
                        .and_modify(|cur| {
                            if item.digest > cur.digest {
                                *cur = item;
                            }
                        })
                        .or_insert(item);
                }
            }
        }
        Ok((copies, items.into_values().collect()))
    }

    /// Answer an inbound [`EntryReconcileRequest`] from `requester` without mutating local storage.
    pub(crate) async fn answer_reconcile_request(
        &self,
        requester: Did,
        request: &EntryReconcileRequest,
        redundancy: u16,
        now_ms: u128,
    ) -> Result<(Vec<PlacedEntry>, Option<EntryReconcileSketch>)> {
        let snapshot = matches!(request.scope, ReconcileScope::AffineStorage)
            .then(|| self.storage_target_snapshot())
            .transpose()?;
        if !self.permits_reconcile_peer(requester, request.scope, redundancy, snapshot.as_ref())? {
            return Ok((Vec::new(), None));
        }
        let need_items = !matches!(request.continuation, ReconcileContinuation::Complete);
        let (copies, items) = match request.scope {
            ReconcileScope::RelayChain => {
                let mut copies = Vec::new();
                for &key in &request.wanted_keys {
                    if !self.admits_relay_copy(key, requester)? {
                        continue;
                    }
                    if let Some(carrier) = self
                        .live_storage_entry(StorageKey::new(EntryKind::RelayMessage, key), now_ms)
                        .await?
                    {
                        copies.push(PlacedEntry::new(key, carrier));
                    }
                }
                let items = if need_items {
                    unique_items_by_key(
                        self.relay_repair_offers(now_ms)
                            .await?
                            .remove(&requester)
                            .unwrap_or_default(),
                    )
                } else {
                    Vec::new()
                };
                (copies, items)
            }
            ReconcileScope::AffineStorage => match snapshot.as_ref() {
                Some(snap) => {
                    self.read_affine_answer_for_peer(
                        requester,
                        redundancy,
                        snap,
                        &request.wanted_keys,
                        need_items,
                        now_ms,
                    )
                    .await?
                }
                None => (Vec::new(), Vec::new()),
            },
        };
        let next_sketch = build_continuation_sketch(
            request.scope,
            request.target_fingerprint,
            request.continuation,
            items,
        );
        Ok((copies, next_sketch))
    }
}

/// Build one strictly key-ascending [`ReconcilePayload::FallbackItems`] page after `after`.
fn build_fallback_page_sketch(
    scope: ReconcileScope,
    after: Option<Did>,
    items: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    let distinct = unique_items_by_key(items);
    let fingerprint = SetFingerprint::of_items(distinct.iter().copied());
    let mut page: Vec<ReconcileItem> = distinct
        .into_iter()
        .filter(|item| after.is_none_or(|cursor| item.key > cursor))
        .take(MAX_RECONCILE_FALLBACK_ITEMS + 1)
        .collect();
    if page.is_empty() {
        return None;
    }
    let has_more = page.len() > MAX_RECONCILE_FALLBACK_ITEMS;
    page.truncate(MAX_RECONCILE_FALLBACK_ITEMS);
    Some(EntryReconcileSketch {
        scope,
        fingerprint,
        payload: ReconcilePayload::FallbackItems {
            items: page,
            has_more,
        },
    })
}

/// Build the next [`EntryReconcileSketch`] answering `continuation`.
fn build_continuation_sketch(
    scope: ReconcileScope,
    target_fingerprint: SetFingerprint,
    continuation: ReconcileContinuation,
    items: Vec<ReconcileItem>,
) -> Option<EntryReconcileSketch> {
    if items.is_empty() {
        return None;
    }
    match continuation {
        ReconcileContinuation::Complete => None,
        ReconcileContinuation::FallbackItems { after } => {
            build_fallback_page_sketch(scope, after, items)
        }
        ReconcileContinuation::MoreSymbols { next_index, count } => {
            let distinct = unique_items_by_key(items);
            let mut encoder = RibltEncoder::from_items(distinct.iter().copied());
            let fingerprint = encoder.fingerprint();
            if fingerprint != target_fingerprint {
                // Concurrent local mutation invalidated the rateless snapshot; switch monotonically
                // to cursor-paged `FallbackItems` instead of restarting `(0, 4)` so two mutating
                // peers can never ping-pong.
                return build_fallback_page_sketch(scope, None, distinct);
            }
            let start_usize = usize::try_from(next_index).unwrap_or(MAX_RIBLT_TOTAL_SYMBOLS);
            let remaining = MAX_RIBLT_TOTAL_SYMBOLS.saturating_sub(start_usize);
            let win_len = usize::from(count)
                .min(MAX_RECONCILE_WINDOW_SYMBOLS)
                .min(remaining);
            if win_len == 0 {
                return None;
            }
            Some(EntryReconcileSketch {
                scope,
                fingerprint,
                payload: ReconcilePayload::Symbols {
                    start_index: next_index,
                    symbols: encoder.produce_window(next_index, win_len),
                },
            })
        }
    }
}
