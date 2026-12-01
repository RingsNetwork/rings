//! Deterministic, transport-free convergence tests for the Chord DHT.
//!
//! These tests pin down the **safety** half of stabilization: for any fixed set
//! of DIDs the converged DHT (successor list, predecessor, finger table) is the
//! *unique fixpoint* of Chord's invariants, and the production pure topology
//! transition (`dht::topology::step`, interpreted by `PeerRing`) must
//! materialise exactly that fixpoint. There is no transport and no message
//! ordering here, so the result is fully deterministic — the *liveness* half
//! (does the async protocol reach the fixpoint under arbitrary message
//! interleavings?) is covered by the integration test (`test_stabilization_*`,
//! which polls) and by the scoped StateRight models in `test_dht_stateright`.
//!
//! ====================================================================
//! FORMAL SPEC (TLA+) — the constraint these tests discharge.
//! Written so it can be lifted verbatim into a `.tla` module and checked
//! with TLC (finite instance) / proved with TLAPS (parametric in N).
//!
//! ---- MODULE ChordConvergence ----------------------------------------
//! EXTENDS Integers, FiniteSets, Sequences
//!
//! CONSTANTS
//!   M,     \* ring order, M = 2^160      (Did is Z/M, see dht/did.rs)
//!   K,     \* successor capacity         (dht_succ_max = 3)
//!   Node,  \* finite set of nodes
//!   Id     \* Id \in [Node -> 0..M-1], the ring position of each node
//!
//! ASSUME Ring ==
//!   /\ M = 2^160  /\ K = 3
//!   /\ Id \in [Node -> 0..(M-1)]
//!   /\ \A a, b \in Node : a # b => Id[a] # Id[b]   \* DIDs distinct
//!
//! \* Clockwise distance from a to b. This IS BiasId: re-centering the ring at
//! \* a, dist(a,b) = (Id[b]-Id[a]) % M = BiasId::new(Id[a],Id[b]).pos().
//! dist(a, b) == (Id[b] - Id[a]) % M
//! Others(n)  == Node \ {n}
//! Min(a, b)  == IF a <= b THEN a ELSE b
//!
//! \* Rank of x among Others(n) by increasing clockwise distance (0-based).
//! Rank(n, x) == Cardinality({ y \in Others(n) : dist(n,y) < dist(n,x) })
//! SeqSet(s) == { s[i] : i \in 1..Len(s) }
//! RankIn(S, n, x) == Cardinality({ y \in S \ {n} : dist(n,y) < dist(n,x) })
//!
//! \* Successors(n): the K nearest forward nodes, ordered by distance. Mirrors
//! \* SuccessorSeq::update (keep the K smallest dist, sorted).
//! SuccessorsOver(S, n) ==
//!   [ i \in 1..Min(K, Cardinality(S \ {n})) |->
//!       CHOOSE x \in S \ {n} : RankIn(S, n, x) = i - 1 ]
//! Successors(n) == SuccessorsOver(Node, n)
//!
//! \* Predecessor(n): nearest node behind = farthest forward. Mirrors
//! \* chord.rs `notify`: pred := d iff bias(pred) < bias(d).
//! Predecessor(n) ==
//!   CHOOSE x \in Others(n) : \A y \in Others(n) : dist(n,x) >= dist(n,y)
//!
//! \* Finger(n, k): nearest forward node at clockwise distance >= 2^k, else
//! \* "none". Fingers are 2^k spaced, NOT linear.
//! \*
//! \* DEVIATION from the Chord paper (intentional): the paper's finger[k] is
//! \* successor((n + 2^k) mod M), which WRAPS, so it is always a live node. This
//! \* operator returns "none" when no known node is at distance >= 2^k (no wrap)
//! \* — deliberately, because it mirrors Rings' `finger.join`, which leaves
//! \* finger[k] = None in that case. So these tests verify Rings' sparse/no-wrap
//! \* finger table, not the paper-accurate wrapping one. Routing/liveness here do
//! \* not lean on high-index wrap fingers (successor list + low/mid fingers
//! \* carry it); a paper-accurate wrapping spec would be a separate exercise.
//! Finger(n, k) ==
//!   LET C == { x \in Others(n) : dist(n,x) >= 2^k } IN
//!   IF C = {} THEN none
//!   ELSE CHOOSE x \in C : \A y \in C : dist(n,x) <= dist(n,y)
//!
//! \* CorrectChord stabilize operation (HMCC/Zave path). This is the default
//! \* production path: `Stabilizer::stabilize` calls `correct_stabilize`, and
//! \* message handling applies `PeerRing::stabilize` to the successor's TopoInfo.
//! InsertKnown(n, cur, candidates) ==
//!   LET Known == {n} \cup SeqSet(cur) \cup candidates IN
//!     SuccessorsOver(Known, n)
//! Improved(n, cur, p) ==
//!   /\ p # none
//!   /\ p # n
//!   /\ (Len(cur) = 0 \/ dist(n, p) < dist(n, Head(cur)))
//! CorrectStabilize(n, cur, topoSucc, topoPred) ==
//!   LET predSet == IF topoPred = none THEN {} ELSE {topoPred}
//!       cand == SeqSet(topoSucc) \cup predSet
//!       next == InsertKnown(n, cur, cand) IN
//!   /\ succ'[n] = next
//!   /\ query'  = IF Improved(n, cur, topoPred) THEN <<topoPred>> ELSE <<>>
//!   /\ notify' = IF Len(next) = 0 THEN <<>> ELSE <<Head(next)>>
//!
//! \* CorrectChord rectify operation (HMCC/Zave path). A notify message from p
//! \* carries one candidate predecessor. Rectify adopts it only when it is
//! \* closer behind n than the current predecessor.
//! RectifyPred(n, curPred, p) ==
//!   IF curPred = none \/ dist(n, curPred) < dist(n, p) THEN p ELSE curPred
//! CorrectRectify(n, curPred, p) ==
//!   /\ p # n
//!   /\ pred'[n] = RectifyPred(n, curPred, p)
//!
//! \* Converged(n): the materialised local state equals the operators above.
//! Converged(n) ==
//!   /\ succ[n]  = Successors(n)
//!   /\ pred[n]  = Predecessor(n)
//!   /\ finger[n] = [ k \in 0..159 |-> Finger(n, k) ]
//!
//! THEOREM Safety == \A n \in Node : Converged(n)  is the UNIQUE fixpoint, and
//!   the production join/notify path materialises it. This is what every test
//!   below asserts — for a covering set of DID layouts (see `Layout`).
//!
//! \* INDUCTION over the node count N (the structure these tests are organised
//! \* around): let P(N) == "for every Node with |Node| = N satisfying Ring,
//! \* the converged state = the operators above".
//! \*   Base   : P(2)  (one forward neighbour, the wrap case).
//! \*   Step   : P(N) => P(N+1). join/notify/finger.join are monotone in the
//! \*            known-node set and the operators are defined by the same
//! \*            min/max-by-dist, so inserting a node only refines each slot
//! \*            toward a strictly-closer candidate, preserving the equality.
//! \* The base cases (N=2,3) and several steps (N up to 8) are discharged
//! \* concretely below; the general P(N) is the TLAPS obligation.
//! ====================================================================

use std::str::FromStr;

use num_bigint::BigUint;

use crate::dht::Chord;
use crate::dht::Did;
use crate::dht::PeerRing;
use crate::dht::PeerRingAction;
use crate::dht::PeerRingRemoteAction;
use crate::dht::TopoInfo;
use crate::error::Result;
use crate::storage::MemStorage;

/// Successor-list capacity; matches `SwarmBuilder::dht_succ_max` (production).
pub(super) const K: usize = crate::dht::topology::DEFAULT_SUCCESSOR_CAPACITY;
/// Ring bit-width; `Did` is `Z/2^160`, the finger table has one slot per bit.
const BITS: usize = 160;

/// The formal operators used by the tests. This is deliberately only a thin
/// wrapper over the production pure topology module, so convergence tests no
/// longer maintain a second Chord oracle.
pub(super) mod spec {
    use super::*;
    pub use crate::dht::topology::dist;

    /// `Successors(n)` — the K nearest forward nodes, in increasing distance.
    pub fn successors(all: &[Did], n: Did) -> Vec<Did> {
        crate::dht::topology::successors(all, n, K)
    }

    /// `Predecessor(n)` — the farthest-forward node (= nearest behind self).
    pub fn predecessor(all: &[Did], n: Did) -> Option<Did> {
        crate::dht::topology::predecessor(all, n)
    }

    /// `CorrectRectify` predecessor transition.
    pub fn correct_rectify_predecessor(me: Did, current: Option<Did>, pred: Did) -> Option<Did> {
        crate::dht::topology::rectify_predecessor(me, current, pred)
    }

    /// The full per-node finger table the spec predicts (one slot per ring bit).
    pub fn finger_table(all: &[Did], n: Did) -> Vec<Option<Did>> {
        crate::dht::topology::finger_table(all, n)
    }

    /// `CorrectStabilize` successor update: merge current successors with the
    /// successor's predecessor and the successor's whole successor list, then
    /// keep the K nearest forward nodes.
    pub fn correct_stabilize_successors(
        me: Did,
        current: &[Did],
        topo_successors: &[Did],
        topo_predecessor: Option<Did>,
    ) -> Vec<Did> {
        crate::dht::topology::stabilize_successors(
            me,
            current,
            topo_successors,
            topo_predecessor,
            K,
        )
    }

    /// `CorrectStabilize` query side effect: ask the successor's predecessor for
    /// its successor list only when that predecessor is a strict improvement over
    /// the old head of the local successor list.
    pub fn correct_stabilize_query(
        me: Did,
        current: &[Did],
        topo_predecessor: Option<Did>,
    ) -> Option<Did> {
        crate::dht::topology::stabilize_query(me, current, topo_predecessor)
    }

    /// `Head(n)` — the nearest forward node of a successor list, the upper end of
    /// the placement interval `(n, head]`.
    pub fn head(me: Did, successors: &[Did]) -> Option<Did> {
        crate::dht::topology::successors(successors, me, 1)
            .first()
            .copied()
    }

    /// `CorrectStabilize` notify side effect: notify the new successor, if any.
    pub fn correct_stabilize_notify(me: Did, next_successors: &[Did]) -> Option<Did> {
        crate::dht::topology::stabilize_notify(me, next_successors)
    }
}

/// Fixed small-ring outputs independent of the production topology oracle.
#[test]
fn test_small_ring_successor_and_predecessor_outputs_are_fixed() {
    let nodes = [
        Did::from(2_u32),
        Did::from(9_u32),
        Did::from(20_u32),
        Did::from(40_u32),
    ];
    let local = Did::from(9_u32);

    assert_eq!(crate::dht::topology::successors(&nodes, local, 3), vec![
        Did::from(20_u32),
        Did::from(40_u32),
        Did::from(2_u32)
    ]);
    assert_eq!(
        crate::dht::topology::predecessor(&nodes, local),
        Some(Did::from(2_u32))
    );
}

#[test]
fn test_stabilization_retains_the_three_nearest_fixed_ring_candidates() {
    let actual = crate::dht::topology::stabilize_successors(
        Did::from(0_u32),
        &[Did::from(8_u32)],
        &[Did::from(2_u32), Did::from(4_u32), Did::from(6_u32)],
        Some(Did::from(1_u32)),
        3,
    );

    assert_eq!(actual, vec![
        Did::from(1_u32),
        Did::from(2_u32),
        Did::from(4_u32)
    ]);
}

/// The ring order, `2^160`.
fn ring() -> BigUint {
    BigUint::from(1u8) << BITS
}

/// A DID at `num/den` of the way round the ring (used for even spacing).
fn did_frac(num: u64, den: u64) -> Did {
    Did::from(ring() * BigUint::from(num) / BigUint::from(den))
}

/// A DID at ring position `2^bit`.
fn did_pow(bit: usize) -> Did {
    Did::from(BigUint::from(1u8) << bit)
}

/// A placement strategy for the DID set under test. This is the test abstraction:
/// every layout yields a `Vec<Did>`, and the assertion is identical across all of
/// them — only the ring structure changes, exercising different operator branches.
/// Shared with `test_dht_trace_replay` so the real-routing test covers the same
/// representative finger-table regimes.
pub(super) enum Layout {
    /// `n` evenly-spaced nodes. Smallest interesting rings / the base cases.
    Even(usize),
    /// `n` nodes at `2^k`-aligned offsets, so each finger slot resolves to a
    /// distinct node — the *fully populated* finger table Chord is designed for.
    Pow2(usize),
    /// The six pathologically-clustered production addresses from the integration
    /// test (gaps spanning 0.61%..37%): immediate successors are only told apart
    /// by high-index fingers. The collapsed-finger regime.
    Clustered,
    /// A node placed *exactly* on a `2^k` boundary, so `dist == 2^k`: exercises
    /// the `>= 2^k` boundary (dyadic tie) in `finger.join` / `Finger`.
    DyadicBoundary,
}

impl Layout {
    /// The DID set for this layout (deterministic, distinct, no keys/transport).
    pub(super) fn dids(&self) -> Vec<Did> {
        match *self {
            Layout::Even(n) => (0..n as u64).map(|i| did_frac(i, n as u64)).collect(),
            // Nodes at 2^(BITS-1), 2^(BITS-2), ..., 2^(BITS-n): doubling gaps, so
            // from the smallest node each finger probe `+2^k` lands on a new node.
            Layout::Pow2(n) => (1..=n).map(|i| did_pow(BITS - i)).collect(),
            Layout::Clustered => [
                "0xcc13321381c4be4d3264588d4573c9529c0167a0",
                "0xdbf2d77c3a8bb59379009ec2ec423b8b58d60dbe",
                "0xd9863aad3267eaadca60adf51464e16d6f79465b",
                "0x8a5f987d1c2cc0fd6e0083df22ba9bd802706348",
                "0x2b5d1f769f346a08cee37f7382495b01126d480a",
                "0xca82ac762999ef4438d09223b01f9bf194cea94e",
            ]
            .iter()
            .map(|s| Did::from_str(s).unwrap())
            .collect(),
            // node0 at 0; node1 exactly 2^100 ahead (the tie); node2 in the far
            // half so the wrap/predecessor branch is also exercised.
            Layout::DyadicBoundary => {
                vec![Did::from(0u32), did_pow(100), did_pow(159)]
            }
        }
    }
}

/// Build the converged DHT for `node` by feeding it every other DID through the
/// production code path (`join` updates successor + finger, `notify` updates
/// predecessor). With full knowledge this is exactly the fixpoint the async
/// stabilizer is supposed to reach.
fn converged_dht(node: Did, all: &[Did]) -> PeerRing {
    let dht = PeerRing::new_with_storage(node, K as u8, Box::new(MemStorage::new()));
    for &other in all {
        if other != node {
            dht.admit_connected(other, None).unwrap();
            dht.notify(other).unwrap();
        }
    }
    dht
}

/// The single parametric assertion (the inductive invariant, instantiated): the
/// production converged state equals the formal operators, for every node.
fn assert_converged_matches_spec(layout: &Layout) {
    let dids = layout.dids();
    assert!(dids.len() >= 2, "need at least two nodes");

    for &n in &dids {
        let dht = converged_dht(n, &dids);

        assert_eq!(
            dht.successors().list().unwrap(),
            spec::successors(&dids, n),
            "successor list mismatch at node {n}"
        );
        assert_eq!(
            *dht.lock_predecessor().unwrap(),
            spec::predecessor(&dids, n),
            "predecessor mismatch at node {n}"
        );
        assert_eq!(
            dht.lock_finger().unwrap().list().clone(),
            spec::finger_table(&dids, n),
            "finger table mismatch at node {n}"
        );
    }
}

fn dht_with_successors(me: Did, successors: &[Did]) -> PeerRing {
    let dht = PeerRing::new_with_storage(me, K as u8, Box::new(MemStorage::new()));
    for &successor in successors {
        dht.successors().update(successor).unwrap();
    }
    dht
}

/// Run one correlated stabilization round against the current head and check
/// the applied report against the spec: the report enters through the same
/// begin, claim, and apply path as production, carrying the round's token.
fn assert_correct_stabilize_matches_spec(
    me: Did,
    current_successors: &[Did],
    topo_successors: &[Did],
    topo_predecessor: Option<Did>,
) {
    let dht = dht_with_successors(me, current_successors);
    let head = spec::head(me, current_successors).expect("stabilization needs a successor head");
    let request_id = uuid::Uuid::from_u128(1);
    let _ = dht.begin_stabilization(request_id).unwrap();
    let claim = dht.claim_stabilization_report(head, request_id).unwrap();
    assert!(
        claim.is_some(),
        "the head's report claims the round's token"
    );
    let action = dht
        .stabilize_reported_by(head, request_id, TopoInfo {
            successors: topo_successors.to_vec(),
            predecessor: topo_predecessor,
            predecessors: topo_predecessor.into_iter().collect(),
            relay_custody: crate::dht::RelayCustody::Holds,
        })
        .unwrap();
    let expected_successors = spec::correct_stabilize_successors(
        me,
        current_successors,
        topo_successors,
        topo_predecessor,
    );
    let mut expected_actions = vec![];
    if let Some(query) = spec::correct_stabilize_query(me, current_successors, topo_predecessor) {
        expected_actions.push(PeerRingAction::RemoteAction(
            query,
            PeerRingRemoteAction::QueryForSuccessorList,
        ));
    }
    if let Some(notify) = spec::correct_stabilize_notify(me, &expected_successors) {
        expected_actions.push(PeerRingAction::RemoteAction(
            notify,
            PeerRingRemoteAction::Notify(me),
        ));
    }
    // Head law: a stabilize that moves the head makes a storage repair round due.
    if spec::head(me, &expected_successors)
        .is_some_and(|head| spec::head(me, current_successors) != Some(head))
    {
        expected_actions.push(PeerRingAction::StorageRepairDue);
    }

    assert_eq!(
        dht.successors().list().unwrap(),
        expected_successors,
        "CorrectStabilize successor list mismatch"
    );
    assert_eq!(
        action,
        PeerRingAction::MultiActions(expected_actions),
        "CorrectStabilize action mismatch"
    );
}

fn assert_correct_rectify_matches_spec(layout: &Layout) -> Result<()> {
    let dids = layout.dids();
    for &me in &dids {
        let current_predecessors = std::iter::once(None)
            .chain(dids.iter().copied().filter(|&did| did != me).map(Some))
            .collect::<Vec<_>>();

        for current in current_predecessors {
            for pred in dids.iter().copied().filter(|&did| did != me) {
                let dht = PeerRing::new_with_storage(me, K as u8, Box::new(MemStorage::new()));
                for other in dids.iter().copied().filter(|&did| did != me) {
                    let _ = dht.admit_connected(other, None)?;
                }
                {
                    let mut predecessor = dht.lock_predecessor()?;
                    *predecessor = current;
                }

                let expected = spec::correct_rectify_predecessor(me, current, pred);
                let successors_before = dht.successors().list()?;
                let fingers_before = dht.lock_finger()?.list().clone();

                dht.notify(pred)?;

                assert_eq!(
                    *dht.lock_predecessor()?,
                    expected,
                    "CorrectRectify predecessor mismatch (me={me}, current={current:?}, pred={pred})"
                );
                assert_eq!(
                    dht.successors().list()?,
                    successors_before,
                    "CorrectRectify changed successors (me={me}, pred={pred})"
                );
                assert_eq!(
                    dht.lock_finger()?.list().clone(),
                    fingers_before,
                    "CorrectRectify changed fingers (me={me}, pred={pred})"
                );
            }
        }
    }
    Ok(())
}

/// Operation conformance for the HMCC/Zave `CorrectRectify` operator:
/// predecessor notifications update only the predecessor slot, using the same
/// closest-behind rule as the formal model.
#[test]
fn test_correct_rectify_matches_predecessor_spec() -> Result<()> {
    for layout in [
        Layout::Even(3),
        Layout::Even(6),
        Layout::Pow2(8),
        Layout::Clustered,
        Layout::DyadicBoundary,
    ] {
        assert_correct_rectify_matches_spec(&layout)?;
    }
    Ok(())
}

/// Inductive ladder P(2)..P(8) on evenly-spaced rings: discharges the base and
/// several inductive steps concretely (the general P(N) is the TLAPS obligation
/// in the module doc).
#[test]
fn test_convergence_inductive_ladder_even() {
    for n in 2..=8 {
        assert_converged_matches_spec(&Layout::Even(n));
    }
}

/// `2^k`-aligned ring (N=8): the finger table is *fully populated* — each slot
/// resolves to a distinct node — so this exercises the whole finger structure,
/// the regime Chord's `O(log N)` routing depends on.
#[test]
fn test_convergence_pow2_full_finger_n8() {
    assert_converged_matches_spec(&Layout::Pow2(8));
}

/// Representative non-uniform layouts: clustered production addresses cover the
/// collapsed-finger regime, and the dyadic layout covers `dist == 2^k` ties.
#[test]
fn test_convergence_representative_non_uniform_layouts() {
    for layout in [Layout::Clustered, Layout::DyadicBoundary] {
        assert_converged_matches_spec(&layout);
    }
}

/// Operation conformance for the HMCC/Zave `CorrectStabilize` operator:
/// a successor's predecessor that is closer than the old head is adopted,
/// queried for its successor list, then notified as the new successor.
#[test]
fn test_correct_stabilize_improved_predecessor_matches_spec() {
    let dids = Layout::Even(5).dids();
    assert_correct_stabilize_matches_spec(
        dids[0],
        &[dids[2]],
        &[dids[3], dids[4], dids[0]],
        Some(dids[1]),
    );
}

/// Even when the successor has no predecessor yet, `CorrectStabilize` still
/// notifies the current successor; the predecessor absence only suppresses the
/// improved-successor query.
#[test]
fn test_correct_stabilize_without_predecessor_still_notifies_successor() {
    let dids = Layout::Even(4).dids();
    assert_correct_stabilize_matches_spec(dids[0], &[dids[1]], &[dids[2], dids[3]], None);
}

/// A successor reporting this node as its predecessor is not an improved
/// successor and must not trigger a self-query.
#[test]
fn test_correct_stabilize_self_predecessor_does_not_query_self() {
    let dids = Layout::Even(3).dids();
    assert_correct_stabilize_matches_spec(dids[0], &[dids[1]], &[dids[2]], Some(dids[0]));
}

/// The production successor list is distance-sorted by `SuccessorSeq::update`;
/// the spec mirror must not depend on the raw order of test fixtures.
#[test]
fn test_correct_stabilize_unsorted_current_successors_matches_spec() {
    let dids = Layout::Even(6).dids();
    assert_correct_stabilize_matches_spec(
        dids[0],
        &[dids[3], dids[1]],
        &[dids[4], dids[5], dids[0]],
        Some(dids[2]),
    );
}

/// A predecessor that is farther than the old successor head may still be
/// learned as a backup successor, but must not trigger the improved-successor
/// query side effect.
#[test]
fn test_correct_stabilize_farther_predecessor_does_not_query() {
    let dids = Layout::Even(6).dids();
    assert_correct_stabilize_matches_spec(
        dids[0],
        &[dids[3], dids[1]],
        &[dids[4], dids[5]],
        Some(dids[2]),
    );
}

/// Duplicate candidates and self references are ignored by `SuccessorSeq`,
/// then the merged known set is truncated to the K nearest forward nodes.
#[test]
fn test_correct_stabilize_deduplicates_self_and_truncates_candidates() {
    let dids = Layout::Even(8).dids();
    assert_correct_stabilize_matches_spec(
        dids[0],
        &[dids[4], dids[0], dids[2], dids[2]],
        &[dids[1], dids[3], dids[5], dids[0]],
        Some(dids[2]),
    );
}

/// `CorrectStabilize` imports the successor's whole successor list: a close
/// node in the last position is learned from this operation (#786).
#[test]
fn test_correct_stabilize_learns_the_last_topo_successor() {
    let dids = Layout::Even(6).dids();
    assert_correct_stabilize_matches_spec(dids[0], &[dids[4]], &[dids[5], dids[1]], None);
}

/// A node without a successor has nobody to query, so no stabilization round
/// begins and no report can be applied.
#[test]
fn test_correct_stabilize_without_successor_begins_no_round() {
    let dids = Layout::Even(2).dids();
    let dht = dht_with_successors(dids[0], &[]);
    let request_id = uuid::Uuid::from_u128(1);

    assert_eq!(
        dht.begin_stabilization(request_id).unwrap(),
        PeerRingAction::None
    );
    assert!(dht
        .claim_stabilization_report(dids[1], request_id)
        .unwrap()
        .is_none());
    assert!(dht.successors().list().unwrap().is_empty());
}
