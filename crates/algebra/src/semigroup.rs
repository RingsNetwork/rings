use std::fmt::Debug;

/// Associative binary operation on a carrier type.
///
/// Law: `a.combine(b).combine(c) == a.combine(b.combine(c))`.
pub trait Semigroup: Sized {
    /// Combine two elements associatively.
    fn combine(self, other: Self) -> Self;
}

/// Associative binary operation with a two-sided identity element.
///
/// Law: `empty().combine(a) == a` and `a.combine(empty()) == a`.
pub trait Monoid: Semigroup {
    /// Return the identity element for [`Semigroup::combine`].
    fn empty() -> Self;
}

/// Monoid whose binary operation is also commutative.
///
/// Law: `a.combine(b) == b.combine(a)`.
pub trait CommutativeMonoid: Monoid {}

/// Assert the semigroup associativity law for a representative finite sample.
pub fn assert_semigroup_laws<T>(values: &[T])
where T: Semigroup + Clone + Eq + Debug {
    for a in values {
        for b in values {
            for c in values {
                let lhs = a.clone().combine(b.clone()).combine(c.clone());
                let rhs = a.clone().combine(b.clone().combine(c.clone()));
                assert_eq!(lhs, rhs);
            }
        }
    }
}

/// Assert the monoid identity and associativity laws for a representative finite sample.
pub fn assert_monoid_laws<T>(values: &[T])
where T: Monoid + Clone + Eq + Debug {
    assert_semigroup_laws(values);

    for a in values {
        assert_eq!(T::empty().combine(a.clone()), *a);
        assert_eq!(a.clone().combine(T::empty()), *a);
    }
}

/// Assert the commutative-monoid laws (identity, associativity, commutativity)
/// for a representative finite sample.
pub fn assert_commutative_monoid_laws<T>(values: &[T])
where T: CommutativeMonoid + Clone + Eq + Debug {
    assert_monoid_laws(values);

    for a in values {
        for b in values {
            assert_eq!(a.clone().combine(b.clone()), b.clone().combine(a.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saturating-addition counter witnessing [`CommutativeMonoid`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct SatCounter(u64);

    impl Semigroup for SatCounter {
        fn combine(self, other: Self) -> Self {
            Self(self.0.saturating_add(other.0))
        }
    }

    impl Monoid for SatCounter {
        fn empty() -> Self {
            Self(0)
        }
    }

    impl CommutativeMonoid for SatCounter {}

    #[test]
    fn saturating_counter_satisfies_commutative_monoid_laws() {
        let samples = [
            SatCounter(0),
            SatCounter(1),
            SatCounter(7),
            SatCounter(u64::MAX - 2),
            SatCounter(u64::MAX),
        ];
        assert_commutative_monoid_laws(&samples);
    }
}
