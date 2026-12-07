use std::fmt::Debug;

/// Join-semilattice for state-based CRDT merge.
///
/// `join` returns the least upper bound of two states from the same carrier.
/// Implementors must make this operation inflationary with respect to the
/// carrier's induced partial order `a <= b iff a.join(b) == b`; because Rust
/// does not expose that order here, the obligation is witnessed through the
/// idempotence, commutativity, and associativity laws below.
///
/// The operation takes both arguments by value to model a pure state transition
/// into a canonical least upper bound. Implementations that need an in-place
/// merge can provide that adapter separately and keep this law-facing
/// signature as the common algebraic surface.
///
/// Law: `a.join(a) == a`.
///
/// Law: `a.join(b) == b.join(a)`.
///
/// Law: `a.join(b).join(c) == a.join(b.join(c))`.
pub trait JoinSemilattice: Sized {
    /// Return the least upper bound of `self` and `other`.
    fn join(self, other: Self) -> Self;
}

/// Assert join-semilattice laws for a representative finite sample.
///
/// This helper checks the state-based CRDT merge laws that imply strong
/// eventual consistency for replicas that observe the same set of deltas in any
/// order, with any duplication.
pub fn assert_join_semilattice_laws<T>(values: &[T])
where T: JoinSemilattice + Clone + Eq + Debug {
    for a in values {
        assert_eq!(a.clone().join(a.clone()), *a);

        for b in values {
            assert_eq!(a.clone().join(b.clone()), b.clone().join(a.clone()));

            for c in values {
                let lhs = a.clone().join(b.clone()).join(c.clone());
                let rhs = a.clone().join(b.clone().join(c.clone()));
                assert_eq!(lhs, rhs);
            }
        }
    }
}

/// Assert strong eventual consistency for one base state and a finite delta set.
///
/// The witness applies the same deltas in forward, reverse, and duplicated
/// schedules. A lawful join-semilattice must materialize the same least upper
/// bound for each schedule.
pub fn assert_strong_eventual_consistency<T>(base: T, deltas: &[T])
where T: JoinSemilattice + Clone + Eq + Debug {
    let forward = deltas
        .iter()
        .cloned()
        .fold(base.clone(), JoinSemilattice::join);
    let reverse = deltas
        .iter()
        .rev()
        .cloned()
        .fold(base.clone(), JoinSemilattice::join);
    let duplicated = deltas
        .iter()
        .cloned()
        .chain(deltas.iter().cloned())
        .fold(base, JoinSemilattice::join);

    assert_eq!(forward, reverse);
    assert_eq!(forward, duplicated);
}

/// Partial (fallible) join-semilattice for fibred CRDT carriers whose merge is
/// defined within a compatibility fibre (for example, entries sharing the same
/// key and kind) and rejected across incompatible fibres.
///
/// Law (Idempotence): `a.try_join(a) == Ok(a)`.
///
/// Law (Commutativity): `a.try_join(b)` and `b.try_join(a)` either both return
/// `Err` or both return `Ok` with equal values.
///
/// Law (Associativity): whenever `a.try_join(b)` and `b.try_join(c)` succeed,
/// `(a ∨ b) ∨ c == a ∨ (b ∨ c)`.
pub trait PartialJoinSemilattice: Sized {
    /// Error returned when two elements belong to incompatible fibres.
    type Error;

    /// Return the least upper bound of `self` and `other` if they are compatible.
    fn try_join(self, other: Self) -> Result<Self, Self::Error>;
}

/// Assert the partial join-semilattice laws (idempotence, commutativity, and
/// associativity on compatible fibres) for a representative finite sample.
pub fn assert_partial_join_semilattice_laws<T>(values: &[T])
where
    T: PartialJoinSemilattice + Clone + Eq + Debug,
    T::Error: Debug,
{
    for a in values {
        let idem = a.clone().try_join(a.clone());
        assert!(
            matches!(&idem, Ok(res) if res == a),
            "idempotence violated for {a:?}: got {idem:?}"
        );

        for b in values {
            let join_ab = a.clone().try_join(b.clone());
            let join_rev = b.clone().try_join(a.clone());
            assert_eq!(join_ab.is_ok(), join_rev.is_ok());
            if let (Ok(lhs_join), Ok(rhs_join)) = (join_ab, join_rev) {
                assert_eq!(lhs_join, rhs_join);

                for c in values {
                    if let Ok(bc_val) = b.clone().try_join(c.clone()) {
                        let lhs = lhs_join.clone().try_join(c.clone());
                        let rhs = a.clone().try_join(bc_val);
                        assert_eq!(lhs.is_ok(), rhs.is_ok());
                        if let (Ok(l), Ok(r)) = (lhs, rhs) {
                            assert_eq!(l, r);
                        }
                    }
                }
            }
        }
    }
}
