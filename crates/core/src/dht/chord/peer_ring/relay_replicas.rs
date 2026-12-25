//! Replicated custody of a [`PeerRing`] (#777; durable-records, Section X): the members its
//! view names for a relay key, its place in a key's chain, which copies it admits, the next
//! member it resolves past its view, and the holds it forwards down a chain until the rest of
//! the chain holds them.
//!
//! ```text
//! Law (Chain replication) a hold goes to h₀; each member forwards it to its next member and
//!                         acknowledges the member it came from once the rest of the chain did;
//!                         the last member acknowledges at once, and h₀ acknowledges the writer
//! Law (Replica admission) a node takes a copy of the carrier at k from s iff its own view makes
//!                         s its previous or its next member of k
//! next member             in the successor list, or past it n₁, the first holder after this
//!                         node, resolved by the owner query and cached until the successor list
//!                         changes or the holder is forgotten: one query serves every key
//! ```
//!
//! A replication is recomputed on the view at every step, so a member that left stops being
//! forwarded to. At most [`UNACKNOWLEDGED_RELAY_HOLDS_MAX`] replications are tracked: a hold
//! taken beyond it is not forwarded and not acknowledged, and its writer sends it again, which
//! tries again. The locks of the replications and of the next holder are leaves of
//! `Law (Lock order)`.

use std::sync::MutexGuard;

use super::PeerRing;
use super::RelayReplications;
use crate::consts::UNACKNOWLEDGED_RELAY_HOLDS_MAX;
use crate::dht::entry::EntryOperation;
use crate::dht::relay_holder::chain_position;
use crate::dht::relay_holder::relay_members;
use crate::dht::relay_holder::ChainNext;
use crate::dht::relay_holder::ChainPosition;
use crate::dht::relay_holder::RelayMembers;
use crate::dht::types::OperationDigest;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// A hold this node took and forwards down the chain of its key, while the rest of the chain
/// has not acknowledged it.
#[derive(Debug)]
pub(crate) struct PendingReplication {
    /// The hold as its writer stamped it, forwarded byte for byte.
    hold: EntryOperation,
    /// The node it came from: the writer at the holder, the previous member at a member.
    upstream: Did,
    /// The next member it was last forwarded to, `None` while the next member is unresolved.
    downstream: Option<Did>,
    /// Whether full hold bytes were already resent to `downstream` after a `StoreOutcome::Refused`.
    /// Limits immediate refusal-triggered resends to one per downstream target (#1442).
    bytes_resent: bool,
}

impl PendingReplication {
    /// Clear `downstream` when it matches `target` so the hold resumes replication.
    fn clear_downstream_if(&mut self, target: Did) {
        if self.downstream == Some(target) {
            self.downstream = None;
            self.bytes_resent = false;
        }
    }
}

/// The first holder after this node past its successor list, as the owner query resolved it.
#[derive(Debug, Default)]
pub(crate) struct NextHolder {
    /// The resolved holder, valid until the successor list changes or it is forgotten.
    holder: Option<Did>,
    /// The key whose owner is asked and has not answered yet, with its correlation token (`Law (Asked)`).
    asked: Option<(Did, uuid::Uuid)>,
}

impl NextHolder {
    /// Record `(key, request_id)` as the single outstanding query iff none is active (`Law (Asked)`).
    fn ask_if_idle(&mut self, key: Did, request_id: uuid::Uuid) -> Option<(Did, uuid::Uuid)> {
        self.asked.is_none().then(|| {
            let query = (key, request_id);
            self.asked = Some(query);
            query
        })
    }

    /// Ensure an outstanding query `(key, request_id)` is recorded when neither a resolved
    /// holder nor an active query exists (`Law (Asked)`).
    fn ensure_asked(&mut self, key: Did, request_id: uuid::Uuid) -> Option<(Did, uuid::Uuid)> {
        if self.holder.is_none() && self.asked.is_none() {
            self.asked = Some((key, request_id));
        }
        self.asked
    }

    /// Consume the outstanding query iff it matches `(key, request_id)` (`Law (Asked)`),
    /// installing `named` when resolved or advancing to `next_query` otherwise.
    fn take_answer(
        &mut self,
        key: Did,
        request_id: uuid::Uuid,
        named: Option<Did>,
        next_query: Option<(Did, uuid::Uuid)>,
    ) -> Option<(Did, uuid::Uuid)> {
        (self.asked == Some((key, request_id)))
            .then(|| match named {
                Some(resolved) => {
                    self.asked = None;
                    self.holder = Some(resolved);
                    None
                }
                None => {
                    self.asked = next_query;
                    self.asked
                }
            })
            .flatten()
    }

    /// Forget `holder` when it matches `peer` (or unconditionally when `peer` is `None`),
    /// returning the downstream peer whose pending replications should be reset.
    fn forget(&mut self, peer: Option<Did>) -> Option<Did> {
        if peer.is_none() {
            self.asked = None;
        }
        let forgotten = (peer.is_none() || self.holder == peer)
            .then(|| self.holder.take())
            .flatten();
        peer.or(forgotten)
    }

    /// Invalidate `holder` or `asked` when `peer` becomes an eligible holder that lies in
    /// `successors` or strictly precedes the resolved holder / advanced query past
    /// `last_successor`.
    fn invalidate_before(
        &mut self,
        last_successor: Option<Did>,
        peer: Did,
        in_successors: bool,
        clear_initial_ask: bool,
    ) -> Option<Did> {
        if in_successors || last_successor.is_none() {
            return self.forget(None);
        }
        let last = last_successor.unwrap_or_default();
        if let Some(current_holder) = self.holder {
            return (peer != current_holder
                && crate::dht::relay_holder::in_arc(last, peer, current_holder))
            .then(|| self.forget(None))
            .flatten();
        }
        if let Some((asked_key, _)) = self.asked {
            let start = last + Did::from(1u32);
            let skipped = (asked_key != start
                && crate::dht::relay_holder::in_arc(last, peer, asked_key - Did::from(1u32)))
                || (clear_initial_ask && asked_key == start);
            if skipped {
                self.asked = None;
            }
        }
        None
    }
}

/// What this node does next with a hold it took, as the holder or a member of its key.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ReplicationStep {
    /// This node ends the chain: acknowledge upstream at once.
    Held,
    /// Forward it to the next member; with its bytes iff `bytes`, else its digest alone, the
    /// next member having been sent it before.
    Forward {
        /// The next member.
        to: Did,
        /// Whether the forward carries the hold's bytes.
        bytes: bool,
    },
    /// The next member lies past the view: ask the owner of `key` (`FindRelayHolder`).
    Ask {
        /// The key past the successor list to ask about.
        key: Did,
        /// The single-use correlation token the owner's answer must echo.
        request_id: uuid::Uuid,
    },
    /// The next member is being resolved, or the hold is not tracked: wait for a resend.
    Wait,
}

/// What an acknowledgement from a next member does.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ReplicaAcknowledgement {
    /// This node forwards no such hold to that node: the acknowledgement is a writer's
    /// (`Law (Acknowledged)`).
    NotReplicated,
    /// The rest of the chain holds it: acknowledge `upstream`.
    Held {
        /// The writer, or the previous member.
        upstream: Did,
    },
}

impl PeerRing {
    /// The members this view names for the relay key `key` (`Law (Members)`).
    pub(crate) fn relay_members(&self, key: Did) -> Result<RelayMembers> {
        Ok(relay_members(
            &self.relay_segment()?,
            key,
            self.relay_replicas(),
        ))
    }

    /// Whether this node is a member of the relay key `key` under its own view.
    pub(crate) fn is_relay_member(&self, key: Did) -> Result<bool> {
        Ok(self.relay_members(key)?.contains(self.did))
    }

    /// Whether this node is a member of the relay key `key` under a hand-off from `sender`:
    /// either under its current view, or under its view with `sender` holding no relay mail
    /// (#1057).
    pub(crate) fn is_relay_member_for_handoff(&self, key: Did, sender: Did) -> Result<bool> {
        Ok(self.is_relay_member(key)?
            || relay_members(
                &self.relay_segment_without(sender)?,
                key,
                self.relay_replicas(),
            )
            .contains(self.did))
    }

    /// This node's place in the chain of `key`, `None` when it is no member.
    pub(crate) fn relay_chain_position(&self, key: Did) -> Result<Option<ChainPosition>> {
        Ok(chain_position(
            &self.relay_segment()?,
            key,
            self.did,
            self.relay_replicas(),
        ))
    }

    /// The next member of `position`: `None` at the chain's end, or while it lies past the view
    /// unresolved.
    fn resolved_next_member(&self, position: ChainPosition) -> Result<Option<Did>> {
        Ok(match position.next {
            ChainNext::End => None,
            ChainNext::Member(next) => Some(next),
            ChainNext::BeyondView => {
                let candidate = self.lock_relay_next_holder()?.holder;
                let neighborhood = self.lock_relay_neighborhood()?;
                candidate.filter(|holder| neighborhood.chains(*holder))
            }
        })
    }

    /// Whether the chain of `key` ends at this node, of rank `position.rank`, although its view
    /// does not show it: the next holder resolved past the view is this node, or a member before
    /// it, so the ring holds fewer holders than `r` and the chain came round.
    fn chain_wraps(&self, key: Did, position: ChainPosition, next: Option<Did>) -> Result<bool> {
        let Some(next) = next else {
            return Ok(false);
        };
        if next == self.did {
            return Ok(true);
        }
        Ok(match self.relay_members(key)? {
            RelayMembers::Members(members) => members
                .iter()
                .take(position.rank)
                .any(|member| *member == next),
            RelayMembers::Unheld | RelayMembers::Unknown => false,
        })
    }

    /// Whether this node takes a copy of the carrier at `key` from `sender` (`Law (Replica
    /// admission)`): its own view makes `sender` its previous or its next member of `key`.
    pub(crate) fn admits_relay_copy(&self, key: Did, sender: Did) -> Result<bool> {
        let Some(position) = self.relay_chain_position(key)? else {
            return Ok(false);
        };
        let next = self.resolved_next_member(position)?;
        Ok(sender != self.did
            && (position.previous == Some(sender)
                || (next == Some(sender) && !self.chain_wraps(key, position, next)?)))
    }

    /// The next member of `key` for this node at `position`, `None` at the chain's end, while
    /// unresolved past the view, or when the chain comes round to a member before it.
    pub(crate) fn relay_chain_next(
        &self,
        key: Did,
        position: ChainPosition,
    ) -> Result<Option<Did>> {
        let next = self.resolved_next_member(position)?;
        if self.chain_wraps(key, position, next)? {
            return Ok(None);
        }
        Ok(next)
    }

    /// Whether `sender` is this node's previous member of `key`, the only node a forwarded hold
    /// is taken from (`Law (Chain replication)`).
    pub(crate) fn is_previous_relay_member(&self, key: Did, sender: Did) -> Result<bool> {
        Ok(self
            .relay_chain_position(key)?
            .is_some_and(|position| position.previous == Some(sender)))
    }

    /// Return `candidate` iff it is a remote peer that currently qualifies as a chain member.
    fn verified_chain_holder(&self, candidate: Option<Did>) -> Result<Option<Did>> {
        let neighborhood = self.lock_relay_neighborhood()?;
        Ok(candidate.filter(|&holder| holder != self.did && neighborhood.chains(holder)))
    }

    /// The chain neighbours of this node, `p₁` and `n₁` (`Law (Chain repair)`): its nearest
    /// previous holder, and the first holder after it, in its successor list or resolved past
    /// it. Every carrier this node keeps as a member has these as its previous and next member,
    /// but at the ends of the chain.
    pub(crate) fn relay_chain_neighbours(&self) -> Result<(Option<Did>, Option<Did>)> {
        let (previous, next) = self.with_relay_view(|state, neighborhood| {
            (
                neighborhood.nearest_previous_holder(state),
                state
                    .successors
                    .iter()
                    .copied()
                    .find(|successor| neighborhood.chains(*successor)),
            )
        })?;
        let next = match next {
            Some(next) => Some(next),
            None => self.verified_chain_holder(self.lock_relay_next_holder()?.holder)?,
        };
        Ok((previous, next))
    }

    /// The chain neighbours of this node that lie beyond its immediate predecessor and successor
    /// list across a storage-less run (#1182): a previous holder separated by a storage-less
    /// predecessor, or a next holder resolved past a storage-less successor list. Immediate
    /// neighbours (`state.predecessor` and `state.successors`) are already managed by Chord
    /// stabilization.
    pub(crate) fn remote_relay_chain_neighbours(&self) -> Result<(Option<Did>, Option<Did>)> {
        self.holds_relay_mail()
            .then(|| {
                let candidate = self.lock_relay_next_holder()?.holder;
                self.with_relay_view(|state, neighborhood| {
                    let previous = state
                        .predecessor()
                        .filter(|&predecessor| !neighborhood.holds(predecessor))
                        .and_then(|_| neighborhood.nearest_previous_holder(state))
                        .filter(|&peer| peer != state.local && !state.successors.contains(&peer));
                    let next = neighborhood
                        .all_successors_storage_less(state)
                        .then(|| {
                            candidate.filter(|&holder| {
                                holder != state.local
                                    && !state.successors.contains(&holder)
                                    && neighborhood.chains(holder)
                            })
                        })
                        .flatten();
                    (previous, next)
                })
            })
            .transpose()
            .map(Option::unwrap_or_default)
    }

    /// Whether `peer` is referenced in `TopologyState` or is a remote relay chain neighbour
    /// (#1182).
    pub(crate) fn retains_active_connection(&self, peer: Did) -> Result<bool> {
        let (remote_prev, remote_next) = self.remote_relay_chain_neighbours()?;
        Ok(
            self.with_topology_state(|topology| topology.references(peer))?
                || remote_prev == Some(peer)
                || remote_next == Some(peer),
        )
    }

    /// The union of `TopologyState::referenced_peers`, active bridge `via` hops, and any remote
    /// relay chain neighbours (#1182, #1256).
    pub(crate) fn referenced_and_chain_peers(&self) -> Result<std::collections::BTreeSet<Did>> {
        let state = self.topology_state()?;
        let mut referenced = state.referenced_peers();
        referenced.extend(
            state
                .bridged
                .values()
                .copied()
                .filter(|&via| via != state.local),
        );
        let (remote_prev, remote_next) = self.remote_relay_chain_neighbours()?;
        referenced.extend(remote_prev.into_iter().chain(remote_next));
        Ok(referenced)
    }

    /// Lock the replications, a leaf of `Law (Lock order)`.
    fn lock_relay_replications(&self) -> Result<MutexGuard<'_, RelayReplications>> {
        self.relay_replications
            .lock()
            .map_err(|_| Error::LockPoisoned)
    }

    /// Lock the next holder, a leaf of `Law (Lock order)`.
    fn lock_relay_next_holder(&self) -> Result<MutexGuard<'_, NextHolder>> {
        self.relay_next_holder
            .lock()
            .map_err(|_| Error::LockPoisoned)
    }

    /// Replicate `hold`, of digest `digest`, which this node took from `upstream` as the holder
    /// or a member of its key (`Law (Chain replication)`); called again on every resend.
    ///
    /// Post: `Held` iff this node ends the chain; `Forward` names the next member, with the
    /// bytes iff it was not forwarded there before, and tracks the replication; `Ask` names the
    /// key to ask the owner of when the next member lies past the view and no query is
    /// outstanding; `Wait` when this node is no member, the next member is being resolved, or
    /// [`UNACKNOWLEDGED_RELAY_HOLDS_MAX`] replications are tracked already.
    pub(crate) fn replicate_relay_hold(
        &self,
        digest: OperationDigest,
        hold: EntryOperation,
        upstream: Did,
    ) -> Result<ReplicationStep> {
        let key = hold.entry().did;
        let Some(position) = self.relay_chain_position(key)? else {
            return Ok(ReplicationStep::Wait);
        };
        let next = self.resolved_next_member(position)?;
        if position.next == ChainNext::End || self.chain_wraps(key, position, next)? {
            self.lock_relay_replications()?.remove(&digest);
            return Ok(ReplicationStep::Held);
        }
        let mut replications = self.lock_relay_replications()?;
        let known = replications
            .get(&digest)
            .and_then(|pending| pending.downstream);
        if !replications.contains_key(&digest)
            && replications.len() >= UNACKNOWLEDGED_RELAY_HOLDS_MAX
        {
            return Ok(ReplicationStep::Wait);
        }
        replications.insert(digest, PendingReplication {
            hold,
            upstream,
            downstream: next,
            bytes_resent: false,
        });
        drop(replications);
        match next {
            Some(to) => Ok(ReplicationStep::Forward {
                to,
                bytes: known != Some(to),
            }),
            None => self.ask_next_relay_holder(),
        }
    }

    /// Ask for the first holder past the successor list (`Law (Asked)`): the owner of the key
    /// just past its last node answers the first holder at or after it.
    ///
    /// Post: `Ask` with that key and `request_id` iff no query is outstanding; `Wait`
    /// otherwise, or without a successor.
    pub(crate) fn ask_next_relay_holder_with_id(
        &self,
        request_id: uuid::Uuid,
    ) -> Result<ReplicationStep> {
        let Some(last) = self.with_topology_state(|state| state.successors.last().copied())? else {
            return Ok(ReplicationStep::Wait);
        };
        let mut next = self.lock_relay_next_holder()?;
        Ok(match next.ask_if_idle(last + Did::from(1u32), request_id) {
            Some((key, request_id)) => ReplicationStep::Ask { key, request_id },
            None => ReplicationStep::Wait,
        })
    }

    /// Ask for the first holder past the successor list (`Law (Asked)`) with a fresh token.
    fn ask_next_relay_holder(&self) -> Result<ReplicationStep> {
        self.ask_next_relay_holder_with_id(crate::utils::new_uuid())
    }

    /// Take `origin`'s answer about `(key, request_id)` to this node's outstanding query for its
    /// next holder (`Law (Asked)`): the holder it names, which is cached, or, when it names none
    /// (or one this node cannot chain through), the position past which the query is asked again
    /// with `next_request_id`.
    ///
    /// Post: `None` for an answer nobody asked for, a mismatched `request_id`, or an `origin`
    /// inconsistent with `key`; `Some((key′, next_request_id))` iff the query is to be asked
    /// again for `key′`; a named holder this node knows to hold no relay mail or suspects is not
    /// taken, and the query advances past it.
    pub(crate) fn take_next_relay_holder_with_id(
        &self,
        key: Did,
        request_id: uuid::Uuid,
        origin: Did,
        holder: Option<Did>,
        horizon: Option<Did>,
        next_request_id: uuid::Uuid,
    ) -> Result<Option<(Did, uuid::Uuid)>> {
        self.with_verified_relay_answer_and_then(origin, key, holder, horizon, |holder, horizon| {
            let named = self.verified_chain_holder(holder)?;
            let next_query = holder
                .or(horizon)
                .filter(|&stepped| stepped != self.did)
                .map(|stepped| stepped + Did::from(1u32))
                .filter(|&next_key| {
                    next_key != self.did
                        && crate::dht::relay_holder::in_arc(key, next_key, self.did)
                })
                .map(|next_key| (next_key, next_request_id));
            Ok(self
                .lock_relay_next_holder()?
                .take_answer(key, request_id, named, next_query))
        })
        .map(Option::flatten)
    }

    /// Take `origin`'s answer about `(key, request_id)` to this node's outstanding query for its
    /// next holder (`Law (Asked)`), issuing a fresh token when the query advances.
    pub(crate) fn take_next_relay_holder(
        &self,
        key: Did,
        request_id: uuid::Uuid,
        origin: Did,
        holder: Option<Did>,
        horizon: Option<Did>,
    ) -> Result<Option<(Did, uuid::Uuid)>> {
        self.take_next_relay_holder_with_id(
            key,
            request_id,
            origin,
            holder,
            horizon,
            crate::utils::new_uuid(),
        )
    }

    /// Whether a next holder past the successor list is currently resolved.
    pub(crate) fn has_resolved_next_relay_holder(&self) -> Result<bool> {
        Ok(self.lock_relay_next_holder()?.holder.is_some())
    }

    /// The `(key, request_id)` of this node's outstanding query for its next holder, to ask
    /// again each pass until it is answered; starts the query with `request_id` when this node
    /// holds relay mail and its entire successor list is storage-less with no holder resolved
    /// past it (#1182).
    pub(crate) fn outstanding_next_relay_holder_query_with_id(
        &self,
        request_id: uuid::Uuid,
    ) -> Result<Option<(Did, uuid::Uuid)>> {
        let existing = self.lock_relay_next_holder()?.asked;
        match existing {
            Some(asked) => Ok(Some(asked)),
            None => self
                .holds_relay_mail()
                .then(|| {
                    self.with_relay_view(|state, neighborhood| {
                        let covers_ring = state.predecessor().is_some_and(|predecessor| {
                            state.successors.last() == Some(&predecessor)
                        });
                        (!covers_ring && neighborhood.all_successors_storage_less(state))
                            .then(|| state.successors.last().copied())
                            .flatten()
                    })
                })
                .transpose()
                .map(Option::flatten)?
                .map_or(Ok(None), |last| {
                    Ok(self
                        .lock_relay_next_holder()?
                        .ensure_asked(last + Did::from(1u32), request_id))
                }),
        }
    }

    /// The `(key, request_id)` of this node's outstanding query for its next holder, to ask
    /// again each pass until it is answered; starts the query when this node holds relay mail and
    /// its entire successor list is storage-less with no holder resolved past it (#1182).
    pub(crate) fn outstanding_next_relay_holder_query(&self) -> Result<Option<(Did, uuid::Uuid)>> {
        self.outstanding_next_relay_holder_query_with_id(crate::utils::new_uuid())
    }

    /// Whether this node asks the owner of `key` with `request_id` for its next holder: an
    /// answer matching `(key, request_id)` is the chain's, not a keeper's hint.
    pub(crate) fn asks_next_relay_holder(&self, key: Did, request_id: uuid::Uuid) -> Result<bool> {
        Ok(self.lock_relay_next_holder()?.asked == Some((key, request_id)))
    }

    /// Forget the resolved next holder when it is `peer`, which left or was suspected, or
    /// whatever it is with `None`, the successor list having changed; any replication waiting on
    /// that forgotten downstream member is marked unforwarded so it resumes to the replacement.
    pub(crate) fn forget_next_relay_holder(&self, peer: Option<Did>) -> Result<()> {
        let target = self.lock_relay_next_holder()?.forget(peer);
        self.clear_downstream_replications_for(target)
    }

    /// Invalidate the cached next holder or advanced query when `peer` becomes eligible and lies
    /// before the resolved holder or advanced query key.
    pub(crate) fn invalidate_next_relay_holder_before(
        &self,
        peer: Did,
        clear_initial_ask: bool,
    ) -> Result<()> {
        if peer == self.did {
            return Ok(());
        }
        let (in_successors, last_successor) = self.with_topology_state(|state| {
            (
                state.successors.contains(&peer),
                state.successors.last().copied(),
            )
        })?;
        let target = self.lock_relay_next_holder()?.invalidate_before(
            last_successor,
            peer,
            in_successors,
            clear_initial_ask,
        );
        self.clear_downstream_replications_for(target)
    }

    /// Clear the downstream replica assignment on any pending hold targeting `target`.
    fn clear_downstream_replications_for(&self, target: Option<Did>) -> Result<()> {
        target
            .map(|target| -> Result<()> {
                self.lock_relay_replications()?
                    .values_mut()
                    .for_each(|pending| pending.clear_downstream_if(target));
                Ok(())
            })
            .transpose()?;
        Ok(())
    }

    /// The holds this node forwards whose next member was unresolved, with the node each came
    /// from: to forward once the next member is resolved.
    pub(crate) fn unforwarded_relay_holds(&self) -> Result<Vec<(EntryOperation, Did)>> {
        Ok(self
            .lock_relay_replications()?
            .values()
            .filter(|pending| pending.downstream.is_none())
            .map(|pending| (pending.hold.clone(), pending.upstream))
            .collect())
    }

    /// Take `member`'s acknowledgement of the hold `digest` (`Law (Chain replication)`).
    ///
    /// Post: `Held { upstream }` iff `member` is the next member this node last forwarded it to,
    /// and the replication is forgotten; `NotReplicated` otherwise.
    pub(crate) fn acknowledge_relay_replica(
        &self,
        digest: OperationDigest,
        member: Did,
    ) -> Result<ReplicaAcknowledgement> {
        let mut replications = self.lock_relay_replications()?;
        let forwarded = replications
            .get(&digest)
            .is_some_and(|pending| pending.downstream == Some(member));
        Ok(match replications.remove(&digest) {
            Some(pending) if forwarded => ReplicaAcknowledgement::Held {
                upstream: pending.upstream,
            },
            Some(pending) => {
                replications.insert(digest, pending);
                ReplicaAcknowledgement::NotReplicated
            }
            None => ReplicaAcknowledgement::NotReplicated,
        })
    }

    /// The hold `digest`, iff this node forwarded it to `member` and has not already resent its
    /// full bytes to `member` (`RelayCarrierRefused` of a forward that carried the digest alone).
    /// Subsequent refusals defer to periodic repair to prevent amplification (#1442).
    pub(crate) fn refused_relay_replica(
        &self,
        digest: OperationDigest,
        member: Did,
    ) -> Result<Option<EntryOperation>> {
        let mut replications = self.lock_relay_replications()?;
        let Some(pending) = replications.get_mut(&digest) else {
            return Ok(None);
        };
        if pending.downstream != Some(member) || pending.bytes_resent {
            return Ok(None);
        }
        pending.bytes_resent = true;
        Ok(Some(pending.hold.clone()))
    }

    /// The hold `digest`, iff this node forwards it: a forward of its digest alone is known.
    pub(crate) fn replicated_relay_hold(
        &self,
        digest: OperationDigest,
    ) -> Result<Option<EntryOperation>> {
        Ok(self
            .lock_relay_replications()?
            .get(&digest)
            .map(|pending| pending.hold.clone()))
    }

    /// Suspect `peer`, a chain neighbour whose probe went unanswered for the chain timeout
    /// (#1070): the chain moves past it, and the change runs the chain exchange at once, as a
    /// loss does (`Law (Event-driven repair)`). Nothing is evicted.
    pub(crate) fn suspect_relay_chain_neighbour(&self, peer: Did) -> Result<()> {
        if self.lock_relay_neighborhood()?.suspect(peer) {
            self.forget_next_relay_holder(Some(peer))?;
            self.relay_chain_changed();
        }
        Ok(())
    }

    /// Record `peer`'s probe answer, `on_time` within the chain timeout: a suspect cleared by
    /// enough on-time answers in a row (`Law (Clearing)`) rejoins the chains it is a member of,
    /// and the change runs the chain exchange at once, restoring its copies.
    pub(crate) fn observe_chain_neighbour_answer(&self, peer: Did, on_time: bool) -> Result<()> {
        if self
            .lock_relay_neighborhood()?
            .observe_answer(peer, on_time)
        {
            self.invalidate_next_relay_holder_before(peer, true)?;
            self.relay_chain_changed();
        }
        Ok(())
    }

    /// The chain changes recorded so far: losses, suspicions and clearings.
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn relay_chain_changes_for_test(&self) -> u64 {
        self.relay_chain_losses.current()
    }

    /// The peers this node suspects for relay custody (#1070): probed on the chain period until
    /// their on-time answers clear them, so `Law (Clearing)` runs on the schedule it states.
    pub(crate) fn relay_suspects(&self) -> Result<Vec<Did>> {
        Ok(self.lock_relay_neighborhood()?.suspects().collect())
    }

    /// Whether `peer` is suspected for relay custody (#1070).
    #[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
    pub(crate) fn is_relay_suspected(&self, peer: Did) -> Result<bool> {
        Ok(!self.lock_relay_neighborhood()?.chains(peer))
    }

    /// Record a change of this node's chains (a chain neighbour lost, suspected, or cleared)
    /// for the chain repair task: it runs the exchange at once (`Law (Event-driven repair)`).
    pub(crate) fn relay_chain_changed(&self) {
        self.relay_chain_repair_due
            .store(true, std::sync::atomic::Ordering::Release);
        self.relay_chain_losses.advance();
    }

    /// Register a listener for the next loss of a chain neighbour (`Law (Event-driven repair)`).
    ///
    /// Pre: the caller checks [`Self::take_relay_chain_repair_due`] after this call and awaits
    /// the listener only when it answers `false` (`Law (Wake)`).
    pub(crate) fn listen_relay_chain_loss(&self) -> event_listener::EventListener {
        self.relay_chain_losses.listen()
    }

    /// Whether a chain neighbour was lost since the last call, clearing it: the chain exchange
    /// is due at once.
    pub(crate) fn take_relay_chain_repair_due(&self) -> bool {
        self.relay_chain_repair_due
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Forget every replication whose hold no member takes any more: its sender proof expired
    /// by `now_ms`, so its writer forgets it too.
    pub(crate) fn prune_relay_replications(&self, now_ms: u128) -> Result<()> {
        self.lock_relay_replications()?
            .retain(|_, pending| pending.hold.hold_is_live_at(now_ms));
        Ok(())
    }
}
