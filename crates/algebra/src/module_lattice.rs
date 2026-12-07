use std::fmt::Debug;

use super::module::assert_module_action_laws;
use super::ring::assert_commutative_ring_laws;
use super::CommutativeRing;
use super::Module;

/// Commutative ring equipped with an infinity norm `||·||_∞`.
///
/// Used to express short-vector and rejection-sampling bounds in ring- and
/// module-LWE cryptography (e.g., ML-KEM and ML-DSA).
///
/// Law: `||0||_∞ == 0`.
///
/// Law: `||-a||_∞ == ||a||_∞`.
///
/// Law: `||a + b||_∞ <= ||a||_∞ + ||b||_∞` (triangle inequality).
pub trait NormedRing: CommutativeRing {
    /// Return the centered infinity norm `||self||_∞`.
    fn infinity_norm(&self) -> u64;
}

/// Quotient polynomial ring `R_q = Z_q[X] / (X^N + 1)` with a centered infinity norm.
///
/// Models the base cyclotomic ring of degree `DEGREE` (a power of two) and odd
/// prime modulus `MODULUS` used in lattice KEMs and signatures.
pub trait CyclotomicRing: NormedRing {
    /// Ring modulus `q`.
    const MODULUS: u64;

    /// Cyclotomic polynomial degree `n` (defining the modulus `X^n + 1`).
    const DEGREE: usize;

    /// Return the canonical representative in `[0, q)` of the `idx`-th coefficient,
    /// or `0` when `idx >= DEGREE`.
    fn coeff(&self, idx: usize) -> u64;

    /// Construct a ring element from a coefficient slice, reducing each entry modulo `q`
    /// and folding higher-degree terms via `X^n = -1`.
    fn from_coeffs(coeffs: &[u64]) -> Self;
}

/// Finite-rank free module `R^k` over a commutative ring `R`, equipped with the
/// canonical bilinear inner product `<x, y> = sum_i x_i * y_i`.
///
/// Law: `<x, y> == <y, x>` (symmetry).
///
/// Law: `<x + y, z> == <x, z> + <y, z>` (bilinearity).
///
/// Law: `<x * r, y> == <x, y> * r` (scalar compatibility).
pub trait FreeModule<R: CommutativeRing>: Module<R> {
    /// Rank `k` of the free module `R^k`.
    const RANK: usize;

    /// Return the canonical bilinear inner product `<self, rhs>` in `R`.
    fn inner_product(&self, rhs: &Self) -> R;
}

/// Number-Theoretic Transform (NTT) isomorphism for a commutative ring `R`.
///
/// Law: `from_ntt(&to_ntt(a)) == a` (bijection).
///
/// Law: `from_ntt(&pointwise_mul(&to_ntt(a), &to_ntt(b))) == a * b` (ring homomorphism).
pub trait NttDomain<R: CommutativeRing> {
    /// Frequency-domain representation of an element of `R`.
    type Ntt: Clone + Eq;

    /// Transform a time-domain ring element into the NTT domain.
    fn to_ntt(poly: &R) -> Self::Ntt;

    /// Invert an NTT-domain representation back to the time-domain ring.
    fn from_ntt(ntt: &Self::Ntt) -> R;

    /// Multiply two elements pointwise in the NTT domain.
    fn pointwise_mul(lhs: &Self::Ntt, rhs: &Self::Ntt) -> Self::Ntt;
}

/// Assert the normed-ring laws (`||0||_∞ == 0`, negation invariance, triangle
/// inequality) alongside the commutative-ring laws for a representative sample.
pub fn assert_normed_ring_laws<R>(values: &[R])
where R: NormedRing + Clone + Eq + Debug {
    assert_commutative_ring_laws(values);
    assert_eq!(R::zero().infinity_norm(), 0);

    for a in values {
        assert_eq!((-a.clone()).infinity_norm(), a.infinity_norm());

        for b in values {
            let sum_norm = (a.clone() + b.clone()).infinity_norm();
            let bound = a.infinity_norm().saturating_add(b.infinity_norm());
            assert!(
                sum_norm <= bound,
                "triangle inequality violated: ||{a:?} + {b:?}||_inf = {sum_norm} > {bound}"
            );
        }
    }
}

/// Assert the free-module inner-product laws (symmetry, bilinearity, scalar
/// compatibility) alongside the module action laws for representative samples.
pub fn assert_free_module_laws<R, M>(scalars: &[R], elements: &[M])
where
    R: CommutativeRing + Clone + Eq + Debug,
    M: FreeModule<R> + Clone + Eq + Debug,
{
    assert_module_action_laws(scalars, elements);

    for x in elements {
        assert_eq!(M::zero().inner_product(x), R::zero());
        assert_eq!(x.inner_product(&M::zero()), R::zero());

        for y in elements {
            assert_eq!(x.inner_product(y), y.inner_product(x));

            for z in elements {
                let lhs = (x.clone() + y.clone()).inner_product(z);
                let rhs = x.inner_product(z) + y.inner_product(z);
                assert_eq!(lhs, rhs);
            }

            for r in scalars {
                let lhs = (x.clone() * r.clone()).inner_product(y);
                let rhs = x.inner_product(y) * r.clone();
                assert_eq!(lhs, rhs);
            }
        }
    }
}

/// Assert the NTT ring-isomorphism laws (round-trip bijection and multiplicative
/// homomorphism) for a representative finite sample.
pub fn assert_ntt_isomorphism_laws<R, D>(values: &[R])
where
    R: CommutativeRing + Clone + Eq + Debug,
    D: NttDomain<R>,
{
    for a in values {
        let a_ntt = D::to_ntt(a);
        assert_eq!(D::from_ntt(&a_ntt), *a);

        for b in values {
            let b_ntt = D::to_ntt(b);
            let prod_ntt = D::pointwise_mul(&a_ntt, &b_ntt);
            assert_eq!(D::from_ntt(&prod_ntt), a.clone() * b.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Add;
    use std::ops::Mul;
    use std::ops::Neg;
    use std::ops::Sub;

    use super::*;
    use crate::AbelianGroup;
    use crate::One;
    use crate::Zero;

    /// Toy ring `Z_5` for witnessing `NormedRing`, `FreeModule`, and `NttDomain`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Z5(u64);

    impl Z5 {
        fn new(v: u64) -> Self {
            Self(v % 5)
        }
    }

    impl Zero for Z5 {
        fn zero() -> Self {
            Self(0)
        }
        fn is_zero(&self) -> bool {
            self.0 == 0
        }
    }

    impl One for Z5 {
        fn one() -> Self {
            Self(1)
        }
    }

    impl Add for Z5 {
        type Output = Self;
        fn add(self, rhs: Self) -> Self {
            Self((self.0 + rhs.0) % 5)
        }
    }

    impl Neg for Z5 {
        type Output = Self;
        fn neg(self) -> Self {
            Self((5 - self.0) % 5)
        }
    }

    impl Sub for Z5 {
        type Output = Self;
        fn sub(self, rhs: Self) -> Self {
            self + (-rhs)
        }
    }

    impl Mul for Z5 {
        type Output = Self;
        fn mul(self, rhs: Self) -> Self {
            Self((self.0 * rhs.0) % 5)
        }
    }

    impl AbelianGroup for Z5 {}
    impl CommutativeRing for Z5 {}

    impl NormedRing for Z5 {
        fn infinity_norm(&self) -> u64 {
            self.0.min(5 - self.0)
        }
    }

    /// Toy 2-vector `Z_5^2` witnessing `FreeModule<Z5>`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Vec2([Z5; 2]);

    impl Zero for Vec2 {
        fn zero() -> Self {
            Self([Z5::zero(), Z5::zero()])
        }
        fn is_zero(&self) -> bool {
            self.0[0].is_zero() && self.0[1].is_zero()
        }
    }

    impl Add for Vec2 {
        type Output = Self;
        fn add(self, rhs: Self) -> Self {
            Self([self.0[0] + rhs.0[0], self.0[1] + rhs.0[1]])
        }
    }

    impl Neg for Vec2 {
        type Output = Self;
        fn neg(self) -> Self {
            Self([-self.0[0], -self.0[1]])
        }
    }

    impl Sub for Vec2 {
        type Output = Self;
        fn sub(self, rhs: Self) -> Self {
            self + (-rhs)
        }
    }

    impl Mul<Z5> for Vec2 {
        type Output = Self;
        fn mul(self, rhs: Z5) -> Self {
            Self([self.0[0] * rhs, self.0[1] * rhs])
        }
    }

    impl AbelianGroup for Vec2 {}
    impl Module<Z5> for Vec2 {}

    impl FreeModule<Z5> for Vec2 {
        const RANK: usize = 2;

        fn inner_product(&self, rhs: &Self) -> Z5 {
            self.0[0] * rhs.0[0] + self.0[1] * rhs.0[1]
        }
    }

    /// Identity NTT domain on `Z_5` (degree 1).
    struct IdentityNtt;

    impl NttDomain<Z5> for IdentityNtt {
        type Ntt = Z5;

        fn to_ntt(poly: &Z5) -> Self::Ntt {
            *poly
        }

        fn from_ntt(ntt: &Self::Ntt) -> Z5 {
            *ntt
        }

        fn pointwise_mul(lhs: &Self::Ntt, rhs: &Self::Ntt) -> Self::Ntt {
            *lhs * *rhs
        }
    }

    #[test]
    fn toy_z5_satisfies_normed_ring_free_module_and_ntt_laws() {
        let scalars = [Z5::new(0), Z5::new(1), Z5::new(2), Z5::new(3), Z5::new(4)];
        assert_normed_ring_laws(&scalars);
        assert_ntt_isomorphism_laws::<Z5, IdentityNtt>(&scalars);

        let elements = [
            Vec2::zero(),
            Vec2([Z5::new(1), Z5::new(0)]),
            Vec2([Z5::new(0), Z5::new(2)]),
            Vec2([Z5::new(3), Z5::new(4)]),
        ];
        assert_free_module_laws(&scalars, &elements);
    }
}
