use std::collections::BTreeMap;
use std::mem;

use super::delivery::SendCompletionOutcome;
use super::egress::Discipline;
use super::egress::Egress;
use super::egress::Protocol;
use super::SwarmTransport;
use crate::algebra::ReconcileItem;
use crate::dht::entry::inbox::is_lasting_witness_failure;
use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::Entry;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::dht::PeerRingAction;
use crate::dht::PeerRingRemoteAction;
use crate::dht::StorageKey;
use crate::dht::StorageSyncDestination;
use crate::dht::StorageSyncPurpose;
use crate::error::Error;
use crate::error::Result;
use crate::message::yield_core_actor_step;
use crate::message::EntrySync;
use crate::message::EntrySyncAck;
use crate::message::EntrySyncPush;
use crate::message::Message;
use crate::message::PayloadSender;
use crate::message::Principal;

/// Maximum number of pending storage-sync acknowledgment capabilities retained per transport.
const STORAGE_SYNC_ACK_CAPACITY: usize = 1024;

/// Map of pending outbound storage-sync ack capabilities keyed by transaction id.
pub(super) type StorageSyncAckMap = BTreeMap<uuid::Uuid, StorageSyncAckCapability>;

/// Send-time proof authorizing cleanup when a matching storage-sync report returns.
pub(super) struct StorageSyncAckCapability {
    /// Wall-clock timestamp in milliseconds when this capability was recorded.
    recorded_at_ms: i64,
    /// Purpose of the outbound storage-sync transfer.
    purpose: StorageSyncPurpose,
    /// Destination mode targeted by the outbound storage-sync transfer.
    destination: StorageSyncDestination,
    /// Peer DID expected to sign and return the storage-sync report.
    expected_receiver: Did,
    /// Entry acknowledgments that the report is authorized to confirm.
    expected_acks: Vec<SyncedEntryAck>,
}

/// How a storage sync payload meets its next hop.
enum StorageSyncSend<'s, 't, D> {
    /// Through an egress, under its discipline (see `swarm::transport::egress`), which the
    /// sender's context fixes: a handler holds only the protocol egress.
    Egress(&'s Egress<'t, D>),
    /// Return once every frame has completed or been cancelled: storage maintenance, inside its
    /// own step deadline, optionally fenced to a captured [`super::CooldownRoute`] and carrying a
    /// pre-armed push cooldown guard settled on final-frame delivery.
    Tracked(
        Option<super::CooldownRoute>,
        Option<crate::dht::DetachedSendWatchGuard>,
    ),
}

/// Outcome of one storage-sync send, enqueued, detached or tracked: local persistence,
/// remote submission (tracked: completion) under `tx_id`, or a cancelled
/// data-plane admission that maintenance must recompute and retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StorageSyncOutcome {
    /// All entries belonged to this node and were persisted locally.
    PersistedLocally,
    /// Entries were submitted to a remote peer under the returned transaction id.
    Sent(uuid::Uuid),
    /// Data-plane admission was cancelled; maintenance must recompute and retry.
    Deferred,
}

impl StorageSyncOutcome {
    /// Return whether the sync payload was submitted to a remote peer.
    #[cfg(test)]
    pub(crate) const fn is_sent(self) -> bool {
        matches!(self, Self::Sent(_))
    }

    /// Return whether the sync send was deferred due to cancelled data-plane admission.
    pub(crate) const fn is_deferred(self) -> bool {
        matches!(self, Self::Deferred)
    }
}

/// Determine the peer DID authorized to acknowledge a storage sync for `destination`.
// Invariant: physical-owner sync proves the final owner identity. Placement-key
// sync proves only the next hop visible from the sender, so a farther receiver
// cannot use its report to delete local storage.
fn expected_storage_sync_receiver(destination: StorageSyncDestination, route_next_hop: Did) -> Did {
    match destination {
        StorageSyncDestination::PhysicalOwner(owner) => owner,
        StorageSyncDestination::PlacementKey(_) => route_next_hop,
    }
}

/// Build the expected [`SyncedEntryAck`] list with custody incarnations for `data`.
fn expected_sync_acks(dht: &PeerRing, data: &[PlacedEntry]) -> Result<Vec<SyncedEntryAck>> {
    data.iter()
        .map(|placed| {
            let incarnation = match placed.custody_incarnation() {
                Some(incarnation) => incarnation,
                None => dht.observe_storage_handoff_incarnation(StorageKey::new(
                    placed.entry.kind,
                    placed.key,
                ))?,
            };
            Ok(
                SyncedEntryAck::new(placed.key, placed.entry.clone().try_into_storage_entry()?)
                    .with_custody_incarnation(incarnation),
            )
        })
        .collect()
}

/// Verify that every reported ack matches a distinct entry in `expected_acks`.
fn validate_report_acks(
    expected_acks: &[SyncedEntryAck],
    reported_acks: &[SyncedEntryAck],
) -> Result<Vec<SyncedEntryAck>> {
    let mut unmatched = expected_acks.to_vec();
    let mut matched = Vec::with_capacity(reported_acks.len());
    for reported_ack in reported_acks {
        let Some(position) = unmatched
            .iter()
            .position(|expected_ack| expected_ack == reported_ack)
        else {
            return Err(Error::InvalidMessage(
                "storage sync report ack was not pending".to_string(),
            ));
        };
        matched.push(unmatched.swap_remove(position));
    }
    Ok(matched)
}

/// Return whether `destination` authorizes persisting an entry placed at `placement`.
fn storage_sync_destination_accepts_placement(
    destination: StorageSyncDestination,
    placement: Did,
) -> bool {
    match destination {
        StorageSyncDestination::PhysicalOwner(_) => true,
        StorageSyncDestination::PlacementKey(key) => key == placement,
    }
}

/// Current execution phase of a [`StorageSyncBatch`].
enum StorageSyncBatchPhase {
    /// Validating inbound entries before any local persistence occurs.
    Validate,
    /// Persisting validated entries into local storage one by one.
    Persist,
}

/// Progress result returned by a single step of [`StorageSyncBatch`].
pub(crate) enum StorageSyncBatchStep {
    /// More validation or persistence steps remain in this batch.
    Pending,
    /// All accepted entries were persisted; carries the acknowledgments to report back.
    Complete(Vec<SyncedEntryAck>),
}

/// Joined entry strictly newer than the sender's pushed copy, paired with the witnessed digest
/// pair so semilattice dominance is recorded only once the reverse repair is actually delivered
/// (or proven unnecessary), preserving asymmetric-edge convergence when cooldown skips a push.
pub(crate) struct ReverseReconcileCandidate {
    /// Local placement key where the inbound entry was joined.
    pub(crate) key: Did,
    /// Digest of the sender's pushed entry before local join.
    pub(crate) remote_digest: [u8; 32],
    /// Digest of the locally joined entry.
    pub(crate) stored_digest: [u8; 32],
    /// Sender peer topology epoch captured before processing the inbound batch.
    pub(crate) owner_epoch: u64,
    /// Shared RAII guard keeping `sender`'s epoch pinned against unrelated FIFO eviction until
    /// `send_reverse_reconcile_repairs` finishes.
    _sender_guard: Option<crate::dht::PeerTransitionGuard>,
    /// Locally joined entry to push back to the sender if not cooled down.
    pub(crate) entry: Entry,
}

/// Incremental two-phase validator and persister for an inbound [`EntrySyncPush`] batch.
pub(crate) struct StorageSyncBatch<'data> {
    /// Admission time shared by validation and persistence, so a value admitted in the
    /// validate phase cannot expire between phases and fail the batch half-written.
    now_ms: u128,
    /// The authenticated sender of the batch (its transaction signer), for the relocation law of
    /// relay inboxes.
    sender: Did,
    /// Ephemeral RAII sender-specific transition guard set by `bump_peer_epochs` if `sender`
    /// leaves or changes membership during validation/persistence (zero retained epoch allocation,
    /// auto-removed on drop).
    sender_guard: Option<crate::dht::PeerTransitionGuard>,
    /// Lazily committed sender epoch allocated only once a persisted entry needs dominance/repair.
    committed_sender_epoch: Option<u64>,
    /// True once `sender_invalidated` was observed tripped during this batch.
    sender_epoch_invalidated: bool,
    /// The principal that delivered the batch, charged with the removes it raises (#907).
    introducer: Principal,
    /// Purpose carried by the inbound sync message.
    purpose: StorageSyncPurpose,
    /// Destination filter carried by the inbound sync message.
    destination: StorageSyncDestination,
    /// Inbound placed entries to validate and persist.
    data: &'data [PlacedEntry],
    /// Index of the next entry in `data` to validate.
    validate_index: usize,
    /// The placement key and admitted value of every entry the batch persists and acknowledges.
    accepted: Vec<(Did, AdmittedEntry)>,
    /// Index of the next entry in `accepted` to persist.
    persist_index: usize,
    /// Joined entries strictly newer than the sender's copy (`stored != remote`) queued for
    /// one-shot reverse additive repair when `sender` is directly connected (#1381, R2-02).
    reverse_repairs: Vec<ReverseReconcileCandidate>,
    /// Active phase of the batch state machine.
    phase: StorageSyncBatchPhase,
}

impl<'data> StorageSyncBatch<'data> {
    /// Create a new batch processor starting in the validation phase.
    pub(crate) fn new(
        msg: &'data EntrySyncPush,
        sender: Did,
        introducer: Principal,
        now_ms: u128,
    ) -> Self {
        Self {
            now_ms,
            sender,
            sender_guard: None,
            committed_sender_epoch: None,
            sender_epoch_invalidated: false,
            introducer,
            purpose: msg.purpose,
            destination: msg.destination,
            data: &msg.data,
            validate_index: 0,
            accepted: Vec::with_capacity(msg.data.len()),
            persist_index: 0,
            reverse_repairs: Vec::new(),
            phase: StorageSyncBatchPhase::Validate,
        }
    }

    /// Attach an ephemeral RAII sender-specific transition guard before validation/persistence.
    fn with_sender_guard(mut self, sender_guard: crate::dht::PeerTransitionGuard) -> Self {
        self.sender_guard = Some(sender_guard);
        self
    }

    /// Lazily commit `sender`'s topology epoch only once a persisted entry actually needs
    /// dominance or reverse-repair bookkeeping; immune to unrelated peer churn and allocates zero
    /// epochs for rejected or identical/no-op batches.
    fn resolve_sender_epoch(&mut self, transport: &SwarmTransport) -> Result<Option<u64>> {
        if self.sender_epoch_invalidated {
            return Ok(None);
        }
        if let Some(epoch) = self.committed_sender_epoch {
            return Ok(Some(epoch));
        }
        let Some(ref guard) = self.sender_guard else {
            return Ok(None);
        };
        match transport
            .dht
            .commit_watched_peer_epoch(self.sender, guard)?
        {
            Some(epoch) => {
                self.committed_sender_epoch = Some(epoch);
                Ok(Some(epoch))
            }
            None => {
                self.sender_epoch_invalidated = true;
                Ok(None)
            }
        }
    }

    /// Drive the batch to completion, yielding between entries when per-entry yielding is enabled.
    async fn run(
        mut self,
        transport: &SwarmTransport,
    ) -> Result<(Vec<SyncedEntryAck>, Vec<ReverseReconcileCandidate>)> {
        let mut persistence_steps_without_yield = 0usize;
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        let mut progress_probe_epoch = None;
        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
        let mut progress_witness_recorded = false;
        loop {
            let previous_persist_index = self.persist_index;
            let step = self.step(transport).await?;
            let persisted = self.persist_index > previous_persist_index;
            if persisted && !per_entry_yield_enabled() {
                persistence_steps_without_yield = persistence_steps_without_yield.saturating_add(1);
                #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                if persistence_steps_without_yield == 1 {
                    progress_probe_epoch = crate::simulation::signal_storage_progress_probe();
                } else if progress_probe_epoch.is_some()
                    && progress_probe_epoch == crate::simulation::storage_progress_epoch()
                {
                    crate::simulation::record_protection_violation(
                        crate::simulation::ProtectionLayer::PerEntryYield,
                    );
                }
            }
            #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
            if persisted
                && per_entry_yield_enabled()
                && progress_probe_epoch.is_none()
                && !progress_witness_recorded
            {
                progress_probe_epoch = crate::simulation::signal_storage_progress_probe();
            }
            match step {
                StorageSyncBatchStep::Pending => {
                    if per_entry_yield_enabled() {
                        yield_core_actor_step().await;
                        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                        if persisted {
                            crate::simulation::record_storage_actor_yield(transport.dht.did);
                        }
                        #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                        if let Some(epoch_before_yield) = progress_probe_epoch.take() {
                            if crate::simulation::storage_progress_epoch()
                                .is_some_and(|epoch| epoch > epoch_before_yield)
                            {
                                crate::simulation::record_storage_progress_between_entries();
                                progress_witness_recorded = true;
                            } else {
                                crate::simulation::record_protection_violation(
                                    crate::simulation::ProtectionLayer::PerEntryYield,
                                );
                            }
                        }
                        persistence_steps_without_yield = 0;
                    }
                }
                StorageSyncBatchStep::Complete(acks) => {
                    return Ok((acks, mem::take(&mut self.reverse_repairs)));
                }
            }
        }
    }

    /// Advance the batch by one validation or persistence step.
    pub(crate) async fn step(
        &mut self,
        transport: &SwarmTransport,
    ) -> Result<StorageSyncBatchStep> {
        match self.phase {
            StorageSyncBatchPhase::Validate => match self.validate_one(transport)? {
                Some(step) => Ok(step),
                None => self.persist_one(transport).await,
            },
            StorageSyncBatchPhase::Persist => self.persist_one(transport).await,
        }
    }

    /// Validate the next inbound entry, transitioning to `Persist` once all entries are checked.
    fn validate_one(&mut self, transport: &SwarmTransport) -> Result<Option<StorageSyncBatchStep>> {
        let Some(placed) = self.data.get(self.validate_index) else {
            self.phase = StorageSyncBatchPhase::Persist;
            return Ok(None);
        };
        self.validate_index += 1;

        // Preservation: every input is validated before the first storage effect, so a
        // placement outside its entry's replica set, a protocol violation, leaves the entire
        // batch unwritten. An entry this receiver cannot admit now (the admission law,
        // which persist relies on, unchecked again) is skipped without an ack, as a
        // relocation the law does not yet permit is: its owner keeps it and may offer it
        // again, and it holds back no other entry of the batch. Such an entry may be honest:
        // live on the sender's clock and not on this one, up to the skew tolerance apart, or
        // stored before the storage cutover in a shape the witness law refuses.
        if should_persist_synced_entry(
            transport,
            self.destination,
            self.purpose,
            self.sender,
            placed,
        )? && self.relay_relocation_permits(transport, placed)?
        {
            placed.validate_placement(transport.storage_redundancy())?;
            match placed
                .entry
                .clone()
                .validate_admissible_at(self.now_ms, transport.network_id)
            {
                Ok(admitted) => self.accepted.push((placed.key, admitted)),
                Err(error) if is_lasting_witness_failure(&error) => tracing::warn!(
                    key = %placed.key,
                    error = ?error,
                    "skipping a synced relay inbox whose witness fails; its owner keeps it"
                ),
                Err(error) => tracing::debug!(
                    key = %placed.key,
                    error = ?error,
                    "skipping a synced entry this node cannot admit; its owner keeps it"
                ),
            }
        }

        Ok(Some(StorageSyncBatchStep::Pending))
    }

    /// Whether the relocation law lets this batch carry `placed`: a data topic always; a relay
    /// inbox as an ownership hand-off from a node that holds relay mail (see
    /// `RelayNeighborhood::relocates_from`), or as an additive copy from another member of its
    /// key (`Law (Replica admission)`, #777).
    ///
    /// Post: `false` skips the entry without acknowledging it, so its owner keeps it and offers
    /// it again on a later pass; it does not fail the batch, as the entry is not invalid, only
    /// not this receiver's to take yet.
    fn relay_relocation_permits(
        &self,
        transport: &SwarmTransport,
        placed: &PlacedEntry,
    ) -> Result<bool> {
        if !placed.entry.kind.is_relay_inbox() {
            return Ok(true);
        }
        if !self.purpose.permits_source_cleanup() {
            return transport.dht.admits_relay_copy(placed.key, self.sender);
        }
        transport.dht.relocates_relay_from(self.sender)
    }

    /// Persist the next accepted entry into local storage, or complete the batch if none remain.
    async fn persist_one(&mut self, transport: &SwarmTransport) -> Result<StorageSyncBatchStep> {
        let Some((key, admitted)) = self.accepted.get(self.persist_index) else {
            return Ok(self.complete());
        };
        let (key, admitted) = (*key, admitted.clone());
        let remote_digest = if self.sender != transport.dht.did && !self.purpose.is_delta() {
            Some(ReconcileItem::of_entry(key, admitted.as_entry())?.digest)
        } else {
            None
        };

        let persist_res = if let Some(baseline) = self.purpose.delta_baseline() {
            transport
                .dht
                .join_admitted_delta_entry(
                    self.now_ms,
                    self.sender,
                    key,
                    baseline,
                    admitted,
                    self.introducer,
                )
                .await
        } else {
            transport
                .dht
                .join_admitted_storage_entry(self.now_ms, key, admitted, self.introducer)
                .await
                .map(|entry| crate::dht::DeltaJoinOutcome::Persisted(Box::new(entry)))
        };

        match persist_res {
            Ok(crate::dht::DeltaJoinOutcome::Rejected) => {
                // Baseline carrier expired, drifted, or was evicted before this `DeltaRepair`
                // arrived: drop the partial delta without persisting (#1467).
                self.accepted.remove(self.persist_index);
            }
            Ok(crate::dht::DeltaJoinOutcome::RejectedReverseFallback(target)) => {
                // Reverse delta missed its baseline (possibly because the last local copy
                // vanished): drop the partial delta and send a one-shot empty-slot reverse offer
                // so the connected peer replies with a full `AdditiveRepair` immediately (#1467).
                self.accepted.remove(self.persist_index);
                self.send_reverse_delta_fallback(transport, target).await;
            }
            Ok(crate::dht::DeltaJoinOutcome::Persisted(stored)) => {
                let stored = *stored;
                if !self.purpose.is_delta()
                    && stored.kind == crate::dht::entry::EntryKind::Data
                    && self.sender != transport.dht.did
                {
                    transport.dht.clear_force_full(self.sender, stored.did)?;
                }
                if let Some(remote_digest) = remote_digest {
                    self.record_post_persist_dominance(transport, key, remote_digest, stored)?;
                }
                #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
                crate::simulation::record_storage_persisted(transport.dht.did);
                self.persist_index += 1;
            }
            // The join would hold more removes than the carrier's bound (#921), or than the
            // sender's share or the removal store's total (#920), or targets an affine slot
            // already occupied by a distinct coset-colliding carrier (`EntryDidNotEqual`, #1381):
            // it changed nothing and is not acknowledged, so the sender keeps its copy while the
            // rest of the batch persists uninterrupted.
            Err(
                error @ (Error::EntryDidNotEqual
                | Error::EntryElementsExceedMax { .. }
                | Error::EntryTombstonesExceedMax { .. }
                | Error::RemovalCapacityExhausted { .. }
                | Error::DataEntryWriteUnauthorized),
            ) => {
                tracing::debug!(
                    %key,
                    %error,
                    "refusing a synced entry past a removal bound; its owner keeps it"
                );
                self.accepted.remove(self.persist_index);
            }
            Err(error) => return Err(error),
        }

        if self.persist_index == self.accepted.len() {
            Ok(self.complete())
        } else {
            Ok(StorageSyncBatchStep::Pending)
        }
    }

    /// Queue a reverse repair or record cooldown dominance when the joined entry still differs
    /// from the sender's full digest.
    fn record_post_persist_dominance(
        &mut self,
        transport: &SwarmTransport,
        key: Did,
        remote_digest: [u8; 32],
        stored: Entry,
    ) -> Result<()> {
        let stored_digest = ReconcileItem::of_entry(key, &stored)?.digest;
        if stored_digest == remote_digest {
            return Ok(());
        }
        if !self.purpose.permits_source_cleanup() && transport.get_connection(self.sender).is_some()
        {
            if let Some(owner_epoch) = self.resolve_sender_epoch(transport)? {
                self.reverse_repairs.push(ReverseReconcileCandidate {
                    key,
                    remote_digest,
                    stored_digest,
                    owner_epoch,
                    _sender_guard: self.sender_guard.clone(),
                    entry: stored,
                });
            }
        } else if !self.sender_epoch_invalidated {
            let expected_epoch = self
                .sender_guard
                .is_some()
                .then(|| self.resolve_sender_epoch(transport))
                .transpose()?
                .flatten();
            if !self.sender_epoch_invalidated {
                transport.dht.record_dominated_reconcile_digest(
                    self.sender,
                    key,
                    remote_digest,
                    stored_digest,
                    expected_epoch,
                )?;
            }
        }
        Ok(())
    }

    /// Send a one-shot empty-slot `DeltaReverseOffer` after a reverse `DeltaRepair` missed its
    /// baseline so the connected peer replies with a full `AdditiveRepair` (#1467).
    async fn send_reverse_delta_fallback(
        &self,
        transport: &SwarmTransport,
        target: crate::dht::ReverseFallbackTarget,
    ) {
        if transport.get_connection(self.sender).is_none() {
            return;
        }
        let items: Vec<_> = target
            .peer_keys
            .into_iter()
            .map(|k| crate::dht::entry::EntryDeltaSummary::empty_fallback(k, target.request_id))
            .collect();
        let Some(summaries) = crate::dht::reconcile::DeltaSummaries::try_from_sorted(items) else {
            return;
        };
        let msg = Message::EntrySync(EntrySync::DeltaReverseOffer(summaries));
        let egress = transport.protocol_egress();
        if let Some(e) = target.owner_epoch {
            let tok = std::sync::Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                self.sender,
                e,
            ));
            let _ = egress
                .with_admission_token(&tok)
                .send_direct_message(msg, self.sender)
                .await;
        } else {
            let _ = egress.send_direct_message(msg, self.sender).await;
        }
    }

    /// Consume the accepted entries and produce the final completion step with their acks.
    fn complete(&mut self) -> StorageSyncBatchStep {
        StorageSyncBatchStep::Complete(
            mem::take(&mut self.accepted)
                .into_iter()
                .map(|(key, admitted)| SyncedEntryAck::new(key, admitted.into_entry()))
                .collect(),
        )
    }
}

/// Return whether the batch runner should yield to the executor between entries.
fn per_entry_yield_enabled() -> bool {
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    {
        crate::simulation::protection_profile().per_entry_yield()
    }
    #[cfg(not(all(test, feature = "dummy", not(target_family = "wasm"))))]
    {
        true
    }
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
#[test]
fn test_per_entry_yield_ablation_reaches_real_storage_batch_policy() {
    assert!(per_entry_yield_enabled());
    let _runtime = crate::simulation::SimulationRuntimeGuard::enter(
        44,
        1_700_000_000_000,
        crate::simulation::ProtectionProfile::without_per_entry_yield(),
    )
    .expect("simulation runtime must install");
    assert!(!per_entry_yield_enabled());
}

/// Return whether this node is authorized and responsible for persisting `placed`.
fn should_persist_synced_entry(
    transport: &SwarmTransport,
    destination: StorageSyncDestination,
    purpose: StorageSyncPurpose,
    sender: Did,
    placed: &PlacedEntry,
) -> Result<bool> {
    match (
        storage_sync_destination_accepts_placement(destination, placed.key),
        placed.entry.kind.is_relay_inbox(),
    ) {
        (false, _) => Ok(false),
        // A relay carrier is persisted by the members of its key alone (`Law (Members)`), or by a
        // member that replaces `sender` under an ownership hand-off (#1057).
        (true, true) => match purpose.permits_source_cleanup() {
            true => transport
                .dht
                .is_relay_member_for_handoff(placed.key, sender),
            false => transport.dht.is_relay_member(placed.key),
        },
        (true, false) => match transport.dht.find_storage_owner(placed.key)? {
            // Invariant: `Some(_)` is the local-storage branch. In non-virtual
            // Chord storage the DID carried by `Some` is the successor witness used
            // for fallback lookup, not a remote-owner denial.
            PeerRingAction::Some(_) => Ok(true),
            PeerRingAction::RemoteAction(_, PeerRingRemoteAction::FindSuccessor(_)) => Ok(false),
            action => Err(Error::unexpected_peer_ring_action(action)),
        },
    }
}

/// Evict the oldest pending sync ack capabilities until `pending` has room for a new entry.
// Post: pending.len() < STORAGE_SYNC_ACK_CAPACITY.
// Preservation: evicting an old pending capability before inserting a new one
// can only make that old report fail validation; it cannot make an unproven
// report delete local storage.
fn evict_storage_sync_acks(pending: &mut StorageSyncAckMap) {
    while pending.len() >= STORAGE_SYNC_ACK_CAPACITY {
        let Some(stale_key) = pending
            .iter()
            .min_by_key(|(tx_id, capability)| (capability.recorded_at_ms, **tx_id))
            .map(|(tx_id, _)| *tx_id)
        else {
            break;
        };
        pending.remove(&stale_key);
    }
}

impl SwarmTransport {
    /// Validate a complete local storage-sync batch before persisting any entry.
    ///
    /// The removes the batch raises are charged to `introducer`, except for an ownership
    /// hand-off from a node this node's view names as the previous owner, which is charged to
    /// the custody principal `χ` (load-bounds paper, Sec. V): such a hand-off carries the range
    /// this node now owns, every entry of which the batch persists only if this node owns it.
    ///
    /// Pre: `sender` is the authenticated origin of the message carrying `msg`, and
    /// `introducer` the principal that delivered it.
    pub(crate) async fn persist_storage_sync_entries(
        &self,
        msg: &EntrySyncPush,
        sender: Did,
        introducer: Principal,
    ) -> Result<Vec<SyncedEntryAck>> {
        let (acks, _) = self
            .persist_storage_sync_entries_with_repairs(msg, sender, introducer)
            .await?;
        Ok(acks)
    }

    /// Validate and persist a storage-sync batch, returning both the source-cleanup acks and any
    /// strictly newer joined entries that should be pushed back to `sender` in one shot.
    pub(crate) async fn persist_storage_sync_entries_with_repairs(
        &self,
        msg: &EntrySyncPush,
        sender: Did,
        introducer: Principal,
    ) -> Result<(Vec<SyncedEntryAck>, Vec<ReverseReconcileCandidate>)> {
        let custody =
            msg.purpose.permits_source_cleanup() && self.dht.names_previous_owner(sender)?;
        let introducer = match custody {
            true => Principal::Custody,
            false => introducer,
        };
        // Register an ephemeral RAII sender-specific transition guard before validation so
        // rejected/identical batches allocate zero peer epochs, unrelated peer churn never
        // suppresses valid reverse repairs, and the guard cleans itself up on drop.
        let sender_guard = self.dht.watch_peer_transitions(sender)?;
        StorageSyncBatch::new(msg, sender, introducer, self.now_ms())
            .with_sender_guard(sender_guard)
            .run(self)
            .await
    }

    /// Record the exact ack capability created by an outbound storage-sync payload.
    ///
    /// Pre: `tx_id` is the transaction id of the payload whose message data is
    /// `EntrySyncPush { purpose, destination, data }`.
    /// Pre: `purpose.permits_source_cleanup()`.
    /// Pre: `route_next_hop` is the `PeerRing::next_hop_for_storage_sync`
    /// result used as that payload's relay next-hop.
    /// Post: a later report for `tx_id` can delete local storage only if its
    /// receiver, destination, and ack values are justified by this recorded
    /// payload and storage-route proof.
    pub(crate) fn record_pending_storage_sync_ack(
        &self,
        tx_id: uuid::Uuid,
        purpose: StorageSyncPurpose,
        destination: StorageSyncDestination,
        route_next_hop: Did,
        data: &[PlacedEntry],
    ) -> Result<()> {
        if !purpose.permits_source_cleanup() {
            return Err(Error::InvalidMessage(
                "storage sync purpose does not permit pending cleanup ack".to_string(),
            ));
        }
        let capability = StorageSyncAckCapability {
            recorded_at_ms: self.now_ms_i64(),
            purpose,
            destination,
            expected_receiver: expected_storage_sync_receiver(destination, route_next_hop),
            expected_acks: expected_sync_acks(&self.dht, data)?,
        };
        let mut pending = self
            .pending_storage_sync_acks
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        evict_storage_sync_acks(&mut pending);
        pending.insert(tx_id, capability);
        Ok(())
    }

    /// Discard any pending storage-sync ack capability recorded under `tx_id`.
    fn remove_pending_storage_sync_ack(&self, tx_id: uuid::Uuid) {
        if let Ok(mut pending) = self.pending_storage_sync_acks.lock() {
            pending.remove(&tx_id);
        }
    }

    /// Consume a pending storage-sync ack capability.
    ///
    /// Pre: transaction and payload signatures have been verified before message
    /// dispatch.
    /// Post: `Ok(acks)` implies the report signer matches the report receiver,
    /// the receiver is admitted by the send-time route proof, and every
    /// returned ack was present in the outbound sync payload for `tx_id`.
    pub(crate) fn take_pending_storage_sync_ack(
        &self,
        tx_id: uuid::Uuid,
        signer: Did,
        report: &EntrySyncAck,
    ) -> Result<Vec<SyncedEntryAck>> {
        if signer != report.receiver {
            return Err(Error::InvalidMessage(
                "storage sync report signer does not match receiver".to_string(),
            ));
        }
        if !report.purpose.permits_source_cleanup() {
            return Err(Error::InvalidMessage(
                "storage sync report purpose does not permit source cleanup".to_string(),
            ));
        }

        let mut pending = self
            .pending_storage_sync_acks
            .lock()
            .map_err(|_| Error::LockPoisoned)?;
        let Some(capability) = pending.get(&tx_id) else {
            return Err(Error::InvalidMessage(
                "storage sync report has no pending capability".to_string(),
            ));
        };
        if capability.purpose != report.purpose {
            return Err(Error::InvalidMessage(
                "storage sync report purpose does not match pending sync".to_string(),
            ));
        }
        if capability.destination != report.destination {
            return Err(Error::InvalidMessage(
                "storage sync report destination does not match pending sync".to_string(),
            ));
        }
        if capability.expected_receiver != signer {
            return Err(Error::InvalidMessage(
                "storage sync report receiver does not match pending sync".to_string(),
            ));
        }
        let acks = validate_report_acks(&capability.expected_acks, &report.acks)?;
        pending.remove(&tx_id);
        Ok(acks)
    }

    /// Resolve any expected tracked forwarding hop and peer-epoch fence for `send`.
    fn storage_sync_epoch_fence<D: Discipline>(
        destination: StorageSyncDestination,
        send: &StorageSyncSend<'_, '_, D>,
    ) -> (Option<Did>, Option<crate::dht::PeerEpochFence>) {
        match send {
            StorageSyncSend::Egress(egress) => {
                let fence = egress.expected_peer_epoch();
                // For a fenced `PhysicalOwner` push with no secondary hop, the send was planned as
                // direct to `fence.primary.0`; defer if a closer successor now intercepts it.
                let expected_hop = fence.and_then(|f| {
                    f.secondary.map(|(h, _)| h).or_else(|| {
                        matches!(destination, StorageSyncDestination::PhysicalOwner(_))
                            .then_some(f.primary.0)
                    })
                });
                (expected_hop, fence)
            }
            StorageSyncSend::Tracked(None, _) => (None, None),
            StorageSyncSend::Tracked(Some((owner_epoch, hop)), _) => {
                let expected_hop = hop.map(|(h, _)| h);
                let fence = match destination {
                    StorageSyncDestination::PhysicalOwner(owner) if *owner_epoch != 0 => {
                        match hop {
                            Some((bridge, bridge_epoch)) if *bridge != owner => {
                                Some(crate::dht::PeerEpochFence::pair(
                                    owner,
                                    *owner_epoch,
                                    *bridge,
                                    *bridge_epoch,
                                ))
                            }
                            _ => Some(crate::dht::PeerEpochFence::single(owner, *owner_epoch)),
                        }
                    }
                    _ => hop.map(|(h, e)| crate::dht::PeerEpochFence::single(h, e)),
                };
                (expected_hop, fence)
            }
        }
    }

    /// Interpret every storage sync send through the same storage outcome.
    /// Local ownership persists directly; successful remote work retains its transaction
    /// identity. Cancellation and deferrable failures revoke any cleanup acknowledgement
    /// capability before returning `Deferred`, so maintenance can safely recompute the route.
    async fn send_storage_sync_as<D: Discipline>(
        &self,
        msg: EntrySyncPush,
        send: StorageSyncSend<'_, '_, D>,
    ) -> Result<StorageSyncOutcome> {
        let (expected_tracked_hop, expected_peer_epoch) =
            Self::storage_sync_epoch_fence(msg.destination, &send);
        if !self.dht.peer_epoch_matches(expected_peer_epoch)? {
            return Ok(StorageSyncOutcome::Deferred);
        }
        let destination = msg.destination.did();
        match self
            .dht
            .next_hop_for_storage_sync(msg.destination)?
            .filter(|next_hop| *next_hop != self.dht.did)
        {
            None => {
                self.persist_storage_sync_entries(&msg, self.dht.did, Principal::Local)
                    .await?;
                Ok(StorageSyncOutcome::PersistedLocally)
            }
            Some(next_hop) => {
                // If tracked repair captured a specific forwarding hop, defer immediately if
                // routing switched to a different hop so cooldowns bind strictly to the hop used.
                if let Some(expected_hop) = expected_tracked_hop {
                    if next_hop != expected_hop {
                        return Ok(StorageSyncOutcome::Deferred);
                    }
                }
                let payload = self
                    .protocol_egress()
                    .originate(
                        Message::EntrySync(EntrySync::Push(msg.clone())),
                        destination,
                        Some(next_hop),
                    )
                    .await?;
                // Revalidate the bound peer epoch after async sequence reservation so a peer
                // disconnect/reconnect during `originate` never queues stale work on the replacement.
                if !self.dht.peer_epoch_matches(expected_peer_epoch)? {
                    return Ok(StorageSyncOutcome::Deferred);
                }
                let tx_id = payload.transaction.tx_id;
                let records_cleanup_ack = msg.purpose.permits_source_cleanup();
                if records_cleanup_ack {
                    self.record_pending_storage_sync_ack(
                        tx_id,
                        msg.purpose,
                        msg.destination,
                        next_hop,
                        &msg.data,
                    )?;
                }
                let send_outcome = match send {
                    StorageSyncSend::Egress(egress) => egress
                        .send_payload_with_outcome(next_hop, payload)
                        .await
                        .map(|outcome| {
                            if egress.admission_token_cancelled() {
                                SendCompletionOutcome::Cancelled
                            } else {
                                outcome
                            }
                        }),
                    StorageSyncSend::Tracked(_, terminal_cooldown) => {
                        self.send_payload_tracked_fenced(
                            payload,
                            expected_peer_epoch,
                            terminal_cooldown,
                        )
                        .await
                    }
                };
                match send_outcome {
                    Ok(SendCompletionOutcome::Succeeded) => Ok(StorageSyncOutcome::Sent(tx_id)),
                    Ok(SendCompletionOutcome::Cancelled) => {
                        if records_cleanup_ack {
                            self.remove_pending_storage_sync_ack(tx_id);
                        }
                        Ok(StorageSyncOutcome::Deferred)
                    }
                    Err(error) => {
                        if records_cleanup_ack {
                            self.remove_pending_storage_sync_ack(tx_id);
                        }
                        if error.is_deferrable_data_plane_send() {
                            Ok(StorageSyncOutcome::Deferred)
                        } else {
                            Err(error)
                        }
                    }
                }
            }
        }
    }

    /// Send storage repair and wait until every frame has completed or cancelled.
    pub(crate) async fn send_storage_sync_tracked(
        &self,
        msg: EntrySyncPush,
    ) -> Result<StorageSyncOutcome> {
        self.send_storage_sync_tracked_on_route(msg, None, None)
            .await
    }

    /// Send storage repair fenced to `expected_route` so cooldowns bind strictly to the hop used,
    /// settling `terminal_cooldown` as soon as the final frame is delivered.
    pub(crate) async fn send_storage_sync_tracked_on_route(
        &self,
        msg: EntrySyncPush,
        expected_route: Option<super::CooldownRoute>,
        terminal_cooldown: Option<crate::dht::DetachedSendWatchGuard>,
    ) -> Result<StorageSyncOutcome> {
        self.send_storage_sync_as(
            msg,
            StorageSyncSend::<Protocol>::Tracked(expected_route, terminal_cooldown),
        )
        .await
    }

    /// Send storage sync through `egress` as a deferrable data-plane effect. A read repair a
    /// handler starts goes through the protocol egress, the only one a handler holds, so it
    /// never waits on the replica it repairs (the inbound-locality law of
    /// `swarm::transport::egress`).
    ///
    /// Backpressure, connection replacement, transport readiness loss, or a
    /// vanished route means this anti-entropy payload was not accepted. These
    /// are not DHT safety failures: they are reported as
    /// [`StorageSyncOutcome::Deferred`], never as an error that would fail the
    /// handler or maintenance step that started the sync.
    ///
    /// Pre: through an egress that returns once queued, `msg` is copy-only: a hand-off registers
    /// a cleanup acknowledgement that only a sender awaiting its outcome can revoke. Every such
    /// caller sends read repair, which `PeerRingAction::sync_entries_for_repair` builds as
    /// `AdditiveRepair`.
    pub(crate) async fn send_storage_sync_or_defer<D: Discipline>(
        &self,
        msg: EntrySyncPush,
        egress: &Egress<'_, D>,
        context: &'static str,
    ) -> Result<StorageSyncOutcome> {
        let purpose = msg.purpose;
        let destination = msg.destination;
        let destination_did = destination.did();
        let entries = msg.data.len();
        let next_hop = self
            .dht
            .next_hop_for_storage_sync(destination)
            .ok()
            .flatten();
        let next_hop_state = next_hop
            .and_then(|did| self.get_connection(did))
            .map(|conn| conn.connection_state());

        let outcome = self
            .send_storage_sync_as(msg, StorageSyncSend::Egress(egress))
            .await?;
        if outcome.is_deferred() {
            tracing::warn!(
                target: "rings_core::storage_sync",
                local = %self.dht.did,
                context,
                purpose = ?purpose,
                destination = ?destination,
                destination_did = %destination_did,
                next_hop = ?next_hop,
                next_hop_state = ?next_hop_state,
                entries,
                "storage sync data-plane send cancelled and deferred"
            );
        }
        Ok(outcome)
    }
}
