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
#[derive(Clone, Copy)]
enum StorageSyncSend<'s, 't, D> {
    /// Through an egress, under its discipline (see `swarm::transport::egress`), which the
    /// sender's context fixes: a handler holds only the protocol egress.
    Egress(&'s Egress<'t, D>),
    /// Return once every frame has completed or been cancelled: storage maintenance, inside its
    /// own step deadline.
    Tracked,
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
    _sender_guard: Option<std::sync::Arc<crate::dht::PeerTransitionGuard>>,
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
    sender_guard: Option<std::sync::Arc<crate::dht::PeerTransitionGuard>>,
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
    fn with_sender_guard(
        mut self,
        sender_guard: std::sync::Arc<crate::dht::PeerTransitionGuard>,
    ) -> Self {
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
        let remote_digest = if self.sender != transport.dht.did {
            Some(ReconcileItem::of_entry(key, admitted.as_entry())?.digest)
        } else {
            None
        };

        match transport
            .dht
            .join_admitted_storage_entry(self.now_ms, key, admitted, self.introducer)
            .await
        {
            Ok(stored) => {
                if let Some(remote_digest) = remote_digest {
                    let stored_digest = ReconcileItem::of_entry(key, &stored)?.digest;
                    if stored_digest != remote_digest {
                        if !self.purpose.permits_source_cleanup()
                            && transport.get_connection(self.sender).is_some()
                        {
                            if let Some(owner_epoch) = self.resolve_sender_epoch(transport)? {
                                // Defer dominance recording until `send_reverse_reconcile_repairs`
                                // confirms delivery (or finds no reverse copy needed), so cooldown
                                // suppression never permanently hides a missed update on an
                                // asymmetric edge.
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
                            let expected_epoch = if self.sender_guard.is_some() {
                                self.resolve_sender_epoch(transport)?
                            } else {
                                None
                            };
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
                    }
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
        let sender_guard = std::sync::Arc::new(self.dht.watch_peer_transitions(sender)?);
        StorageSyncBatch::new(msg, sender, introducer, self.now_ms())
            .with_sender_guard(sender_guard)
            .run(self)
            .await
    }

    /// Send one-shot reverse `AdditiveRepair` deliveries back to `sender` when local join
    /// produced strictly newer carriers than `sender`'s pushed entries.
    ///
    /// Actions across all candidates are coalesced before cooldown filtering so multiple local
    /// placements of the same entry join cleanly into one reverse payload. Per-`(sender, key)`
    /// push cooldowns break ping-pong loops on hot `EntryKind::Data` carriers under concurrent
    /// writes, and dominance digests are recorded only for candidates whose reverse deliveries
    /// were all queued (or unnecessary), preserving asymmetric-edge convergence after expiry.
    pub(crate) async fn send_reverse_reconcile_repairs(
        &self,
        sender: Did,
        reverse_repairs: &[ReverseReconcileCandidate],
    ) -> Result<()> {
        let Some(first) = reverse_repairs.first() else {
            return Ok(());
        };
        if self.get_connection(sender).is_none() {
            return Ok(());
        }
        // Use the `owner_epoch` captured before the inbound batch persisted its entries and
        // discard stale work immediately if `sender` was already replaced.
        let owner_epoch = first.owner_epoch;
        if self.dht.active_peer_topology_epoch(sender)? != Some(owner_epoch) {
            return Ok(());
        }
        let redundancy = self.storage_redundancy();
        let mut reverse_actions = Vec::with_capacity(reverse_repairs.len());
        let mut needs_reverse_did = std::collections::BTreeSet::new();
        for candidate in reverse_repairs {
            let action =
                self.dht
                    .reverse_repair_action_for_peer(sender, &candidate.entry, redundancy)?;
            if !matches!(action, PeerRingAction::None) {
                needs_reverse_did.insert(candidate.entry.did);
                reverse_actions.push(action);
            }
        }
        let egress = self.protocol_egress();
        let mut incomplete_dids = std::collections::BTreeSet::new();
        let mut sent_tokens_by_did: BTreeMap<
            Did,
            Vec<std::sync::Arc<crate::dht::SendAdmissionToken>>,
        > = BTreeMap::new();
        for delivery in PeerRingAction::from(reverse_actions).coalesced_storage_sync_deliveries()? {
            let mut push = EntrySyncPush::from_delivery(delivery);
            let check_now_ms = self.now_ms();
            let mut eligible = Vec::with_capacity(push.data.len());
            for placed in push.data {
                // Only throttle `EntryKind::Data` reverse pushes; relay inboxes are small and
                // converge through explicit hold receipts.
                if !placed.entry.kind.is_relay_inbox()
                    && self.is_peer_entry_push_cooled_down(sender, placed.key, check_now_ms)?
                {
                    incomplete_dids.insert(placed.entry.did);
                    continue;
                }
                eligible.push(placed);
            }
            if eligible.is_empty() {
                continue;
            }
            let batch_dids: Vec<Did> = eligible.iter().map(|placed| placed.entry.did).collect();
            let sent_data_keys: Vec<Did> = eligible
                .iter()
                .filter(|placed| !placed.entry.kind.is_relay_inbox())
                .map(|placed| placed.key)
                .collect();
            push.data = eligible;
            if self.dht.active_peer_topology_epoch(sender)? != Some(owner_epoch) {
                return Ok(());
            }
            let token = std::sync::Arc::new(crate::dht::SendAdmissionToken::for_peer_epoch(
                sender,
                owner_epoch,
            ));
            let tracked_egress = egress.with_admission_token(&token);
            let outcome = self
                .send_storage_sync_or_defer(push, &tracked_egress, "reverse_reconcile_repair")
                .await?;
            if matches!(outcome, StorageSyncOutcome::Sent(_)) {
                let completed_at_ms = self.now_ms();
                for did in batch_dids {
                    sent_tokens_by_did
                        .entry(did)
                        .or_default()
                        .push(std::sync::Arc::clone(&token));
                }
                self.record_peer_entry_pushes_sent(
                    sender,
                    &sent_data_keys,
                    completed_at_ms,
                    owner_epoch,
                    Some(&token),
                )?;
            } else {
                incomplete_dids.extend(batch_dids);
            }
        }
        self.record_reverse_reconcile_dominance(
            sender,
            owner_epoch,
            reverse_repairs,
            &needs_reverse_did,
            &incomplete_dids,
            &sent_tokens_by_did,
        )
    }

    /// Record permanent dominance (fenced by `owner_epoch`) for candidates needing no reverse push
    /// and provisional token-bound dominance for candidates whose reverse batches were all queued.
    fn record_reverse_reconcile_dominance(
        &self,
        sender: Did,
        owner_epoch: u64,
        reverse_repairs: &[ReverseReconcileCandidate],
        needs_reverse_did: &std::collections::BTreeSet<Did>,
        incomplete_dids: &std::collections::BTreeSet<Did>,
        sent_tokens_by_did: &BTreeMap<Did, Vec<std::sync::Arc<crate::dht::SendAdmissionToken>>>,
    ) -> Result<()> {
        for candidate in reverse_repairs {
            if !needs_reverse_did.contains(&candidate.entry.did) {
                self.dht.record_dominated_reconcile_digest(
                    sender,
                    candidate.key,
                    candidate.remote_digest,
                    candidate.stored_digest,
                    Some(owner_epoch),
                )?;
            } else if !incomplete_dids.contains(&candidate.entry.did) {
                if let Some(tokens) = sent_tokens_by_did.get(&candidate.entry.did) {
                    let recorded_at_ms = self.now_ms();
                    self.dht.record_provisional_dominated_reconcile_digest(
                        sender,
                        candidate.key,
                        (candidate.remote_digest, candidate.stored_digest),
                        owner_epoch,
                        recorded_at_ms,
                        tokens,
                    )?;
                }
            }
        }
        Ok(())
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

    /// Interpret every storage sync send through the same storage outcome.
    /// Local ownership persists directly; successful remote work retains its transaction
    /// identity. Cancellation and deferrable failures revoke any cleanup acknowledgement
    /// capability before returning `Deferred`, so maintenance can safely recompute the route.
    async fn send_storage_sync_as<D: Discipline>(
        &self,
        msg: EntrySyncPush,
        send: StorageSyncSend<'_, '_, D>,
    ) -> Result<StorageSyncOutcome> {
        let expected_peer_epoch = match send {
            StorageSyncSend::Egress(egress) => egress.expected_peer_epoch(),
            StorageSyncSend::Tracked => None,
        };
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
                    StorageSyncSend::Tracked => self.send_payload_tracked(payload).await,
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
        self.send_storage_sync_as(msg, StorageSyncSend::<Protocol>::Tracked)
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
