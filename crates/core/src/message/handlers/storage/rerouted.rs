//! The remote placements of user DHT operations: the instances of
//! `swarm::transport::Placement` that the rerouting driver (`swarm::transport::reroute`)
//! composes with the rerouting automaton.
//!
//! `storage_fetch` sends one `SearchEntry` and `operate_entry` (store, append, tombstone,
//! relay-inbox writes) one `OperateEntry` per remote placement. Each instance supplies
//! the per-placement `Compute`, the same DHT function the whole operation used to plan it
//! ([`PeerRing::lookup_placement`], [`PeerRing::operate_route`]), so a rerouted placement goes
//! where a fresh operation would, and the local settlement a recomputed route may reach. A
//! settlement reached after a deferral is the placement's single effect: the deferred send had
//! none.
//!
//! How many attempts a placement makes is its caller's [`Attempts`]: a user operation reroutes
//! (`Attempts::Rerouted`, through `Swarm::scoped_storage`), while writes originated on the
//! inbound path (a relay hold for an offline destination, inbox retirement) make one attempt
//! (`Attempts::Single`), as before #859, so no inbound lane is ever held by a rerouting wait.
//!
//! [`Attempts`]: crate::swarm::transport::Attempts

use std::sync::Arc;

use crate::dht::entry::AdmittedEntry;
use crate::dht::entry::EntryLookupKey;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::LookupSettlement;
use crate::dht::OperateRoute;
use crate::dht::PeerRing;
use crate::dht::PlacementLookup;
use crate::error::Result;
use crate::message::types::EntryMutate;
use crate::message::types::EntryQuery;
use crate::message::types::Message;
use crate::message::types::OperationDigest;
use crate::message::types::StoreOutcome;
use crate::message::Principal;
use crate::swarm::transport::Placement;
use crate::swarm::transport::Route;
use crate::swarm::transport::SwarmTransport;

/// One placement of `storage_fetch`: a `SearchEntry` for `query`.
pub(super) struct LookupPlacement {
    /// The placement interrogated.
    pub(super) query: EntryLookupKey,
    /// Redundancy of the lookup round the response must match.
    pub(super) redundancy: u16,
}

impl LookupPlacement {
    /// The `EntryQuery::Affine` message that interrogates `query` for this lookup round.
    pub(super) fn message(&self, query: EntryLookupKey) -> Box<Message> {
        Box::new(Message::EntryQuery(EntryQuery::affine(
            query.resource,
            query.placement,
            self.redundancy,
        )))
    }
}

impl Placement for LookupPlacement {
    type Local = LookupSettlement;

    async fn route(&self, dht: &PeerRing) -> Result<Route<LookupSettlement>> {
        Ok(
            match dht
                .lookup_placement(self.query, true, dht.read_epoch_ms())
                .await?
            {
                PlacementLookup::Settled(settlement) => Route::Local(settlement),
                PlacementLookup::Remote { next, query } => Route::Remote {
                    next,
                    message: self.message(query),
                },
            },
        )
    }

    async fn settle(&self, transport: &Arc<SwarmTransport>, local: LookupSettlement) -> Result<()> {
        match local {
            LookupSettlement::Found(entry) => {
                let admitted = AdmittedEntry::stored(*entry);
                let now_ms = transport.now_ms();
                // As every reply: counted as the round's answer only once the cache serves it.
                super::cache_admitted_lookup_reply_at(
                    transport,
                    self.query.resource,
                    self.redundancy,
                    admitted.clone(),
                    now_ms,
                )
                .await?;
                super::repair_observed_storage_misses(
                    transport.clone(),
                    admitted,
                    Principal::Local,
                    self.redundancy,
                )
                .await
            }
            LookupSettlement::Missed(miss) => {
                transport.observe_storage_misses(self.query.resource, self.redundancy, [miss])
            }
        }
    }
}

/// One placement of `operate_entry`: an `OperateEntry` carrying the stamped operation.
pub(super) struct OperatePlacement(pub(super) PlacedEntryOperation);

impl OperatePlacement {
    /// The `EntryMutate::Placed` message that carries this placement's operation.
    pub(super) fn message(&self) -> Box<Message> {
        Box::new(Message::EntryMutate(EntryMutate::Placed(self.0.clone())))
    }
}

impl Placement for OperatePlacement {
    type Local = ();

    async fn route(&self, dht: &PeerRing) -> Result<Route<()>> {
        Ok(
            match dht.operate_route(self.0.placement, self.0.op.kind())? {
                OperateRoute::Owned => Route::Local(()),
                OperateRoute::Remote(next) => Route::Remote {
                    next,
                    message: self.message(),
                },
            },
        )
    }

    /// Apply the operation here, the owner its placement reached after a deferral, and, for a
    /// reported one, take its report here: no owner elsewhere will (`operate_entry_reported`).
    async fn settle(&self, transport: &Arc<SwarmTransport>, (): ()) -> Result<()> {
        let dht = &transport.dht;
        let op = self.0.op.clone();
        let applied = dht
            .operate_storage_entry(
                transport.now_ms(),
                self.0.placement,
                op,
                dht.did,
                Principal::Local,
            )
            .await;
        if self.0.report {
            let outcome = match applied {
                Ok(()) => StoreOutcome::Stored,
                Err(_) => StoreOutcome::Refused,
            };
            transport.store_reports.report(
                OperationDigest::of(&self.0.op)?,
                self.0.placement,
                outcome,
            );
        }
        applied
    }
}
