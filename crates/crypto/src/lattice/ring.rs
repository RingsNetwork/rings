//! Generic cyclotomic quotient polynomial ring `R_q = Z_q[X]/(X^N + 1)` and
//! finite-rank free module `R_q^K` for module-lattice cryptography.
//!
//! Polynomials and module vectors store their coefficients on the heap (`Box<[u64]>` /
//! `Box<[R]>`) so large parameter sets (`N = 256`, `K = 3` or `4`) stay safe on
//! constrained WASM stacks.

use std::ops::Add;
use std::ops::Mul;
use std::ops::Neg;
use std::ops::Sub;

use rings_algebra::AbelianGroup;
use rings_algebra::CommutativeRing;
use rings_algebra::CyclotomicRing;
use rings_algebra::FreeModule;
use rings_algebra::Module;
use rings_algebra::NormedRing;
use rings_algebra::NttDomain;
use rings_algebra::One;
use rings_algebra::Zero;

/// Quotient polynomial ring element in `R_q = Z_q[X] / (X^N + 1)`.
///
/// Every coefficient is maintained in canonical form `[0, Q)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CyclotomicPoly<const N: usize, const Q: u64> {
    /// Heap-allocated coefficient vector of length `N`, reduced modulo `Q`.
    coeffs: Box<[u64]>,
}

/// Add two canonical residues `a, b ∈ [0, Q)` modulo `Q`.
fn add_mod(a: u64, b: u64, q: u64) -> u64 {
    ((a as u128 + b as u128) % (q as u128)) as u64
}

/// Subtract canonical residue `b` from `a` modulo `Q`.
fn sub_mod(a: u64, b: u64, q: u64) -> u64 {
    if a >= b {
        a - b
    } else {
        q - (b - a)
    }
}

/// Negate a canonical residue `a ∈ [0, Q)` modulo `Q`.
fn neg_mod(a: u64, q: u64) -> u64 {
    if a == 0 {
        0
    } else {
        q - a
    }
}

impl<const N: usize, const Q: u64> CyclotomicPoly<N, Q> {
    /// Return the underlying canonical coefficient slice of length `N`.
    pub fn coeffs(&self) -> &[u64] {
        &self.coeffs
    }
}

impl<const N: usize, const Q: u64> Zero for CyclotomicPoly<N, Q> {
    fn zero() -> Self {
        Self {
            coeffs: vec![0_u64; N].into_boxed_slice(),
        }
    }

    fn is_zero(&self) -> bool {
        self.coeffs.iter().all(|&c| c == 0)
    }
}

impl<const N: usize, const Q: u64> One for CyclotomicPoly<N, Q> {
    fn one() -> Self {
        let mut coeffs = vec![0_u64; N];
        if let Some(first) = coeffs.first_mut() {
            *first = 1 % Q;
        }
        Self {
            coeffs: coeffs.into_boxed_slice(),
        }
    }
}

impl<const N: usize, const Q: u64> Add for CyclotomicPoly<N, Q> {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        let coeffs = self
            .coeffs
            .iter()
            .zip(rhs.coeffs.iter())
            .map(|(&a, &b)| add_mod(a, b, Q))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { coeffs }
    }
}

impl<const N: usize, const Q: u64> Neg for CyclotomicPoly<N, Q> {
    type Output = Self;

    fn neg(self) -> Self::Output {
        let coeffs = self
            .coeffs
            .iter()
            .map(|&a| neg_mod(a, Q))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { coeffs }
    }
}

impl<const N: usize, const Q: u64> Sub for CyclotomicPoly<N, Q> {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        self + (-rhs)
    }
}

impl<const N: usize, const Q: u64> Mul for CyclotomicPoly<N, Q> {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self::Output {
        let mut out = vec![0_u64; N];
        let q128 = Q as u128;

        for (i, &a) in self.coeffs.iter().enumerate() {
            if a == 0 {
                continue;
            }
            let a128 = a as u128;
            for (j, &b) in rhs.coeffs.iter().enumerate() {
                if b == 0 {
                    continue;
                }
                let prod = ((a128 * b as u128) % q128) as u64;
                let deg = i + j;
                if deg < N {
                    if let Some(slot) = out.get_mut(deg) {
                        *slot = add_mod(*slot, prod, Q);
                    }
                } else if let Some(slot) = out.get_mut(deg - N) {
                    *slot = sub_mod(*slot, prod, Q);
                }
            }
        }

        Self {
            coeffs: out.into_boxed_slice(),
        }
    }
}

impl<const N: usize, const Q: u64> AbelianGroup for CyclotomicPoly<N, Q> {}

impl<const N: usize, const Q: u64> CommutativeRing for CyclotomicPoly<N, Q> {}

impl<const N: usize, const Q: u64> NormedRing for CyclotomicPoly<N, Q> {
    fn infinity_norm(&self) -> u64 {
        self.coeffs.iter().map(|&c| c.min(Q - c)).max().unwrap_or(0)
    }
}

impl<const N: usize, const Q: u64> CyclotomicRing for CyclotomicPoly<N, Q> {
    const MODULUS: u64 = Q;
    const DEGREE: usize = N;

    fn coeff(&self, idx: usize) -> u64 {
        self.coeffs.get(idx).copied().unwrap_or(0)
    }

    fn from_coeffs(coeffs: &[u64]) -> Self {
        let mut out = vec![0_u64; N];
        if N > 0 {
            for (idx, &raw) in coeffs.iter().enumerate() {
                let c = raw % Q;
                if c == 0 {
                    continue;
                }
                let pos = idx % N;
                let negate = (idx / N) % 2 == 1;
                if let Some(slot) = out.get_mut(pos) {
                    *slot = if negate {
                        sub_mod(*slot, c, Q)
                    } else {
                        add_mod(*slot, c, Q)
                    };
                }
            }
        }
        Self {
            coeffs: out.into_boxed_slice(),
        }
    }
}

/// Finite-rank free module vector `R^K` over a commutative ring `R`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModuleVec<R, const K: usize> {
    /// Heap-allocated entries of length `K`.
    entries: Box<[R]>,
}

impl<R, const K: usize> ModuleVec<R, K> {
    /// Construct a module vector from a fixed-size array of `K` ring elements.
    pub fn from_entries(entries: [R; K]) -> Self {
        Self {
            entries: Vec::from(entries).into_boxed_slice(),
        }
    }

    /// Return the underlying entries slice of length `K`.
    pub fn entries(&self) -> &[R] {
        &self.entries
    }
}

impl<R: CommutativeRing, const K: usize> Zero for ModuleVec<R, K> {
    fn zero() -> Self {
        let entries = (0..K)
            .map(|_| R::zero())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { entries }
    }

    fn is_zero(&self) -> bool {
        self.entries.iter().all(Zero::is_zero)
    }
}

impl<R: CommutativeRing, const K: usize> Add for ModuleVec<R, K> {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        let entries = self
            .entries
            .into_vec()
            .into_iter()
            .zip(rhs.entries.into_vec())
            .map(|(a, b)| a + b)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { entries }
    }
}

impl<R: CommutativeRing, const K: usize> Neg for ModuleVec<R, K> {
    type Output = Self;

    fn neg(self) -> Self::Output {
        let entries = self
            .entries
            .into_vec()
            .into_iter()
            .map(|a| -a)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { entries }
    }
}

impl<R: CommutativeRing, const K: usize> Sub for ModuleVec<R, K> {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        self + (-rhs)
    }
}

impl<R: CommutativeRing + Clone, const K: usize> Mul<R> for ModuleVec<R, K> {
    type Output = Self;

    fn mul(self, rhs: R) -> Self::Output {
        let entries = self
            .entries
            .into_vec()
            .into_iter()
            .map(|a| a * rhs.clone())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { entries }
    }
}

impl<R: CommutativeRing, const K: usize> AbelianGroup for ModuleVec<R, K> {}

impl<R: CommutativeRing + Clone, const K: usize> Module<R> for ModuleVec<R, K> {}

impl<R: CommutativeRing + Clone, const K: usize> FreeModule<R> for ModuleVec<R, K> {
    const RANK: usize = K;

    fn inner_product(&self, rhs: &Self) -> R {
        self.entries
            .iter()
            .zip(rhs.entries.iter())
            .fold(R::zero(), |acc, (a, b)| acc + a.clone() * b.clone())
    }
}

/// NIST FIPS 203 (`ML-KEM`) cyclotomic ring `Z_3329[X] / (X^256 + 1)`.
pub type MlKemRing = CyclotomicPoly<256, 3329>;

/// NIST FIPS 203 (`ML-KEM`) rank-`K` free module over [`MlKemRing`].
pub type MlKemModule<const K: usize> = ModuleVec<MlKemRing, K>;

/// NIST FIPS 204 (`ML-DSA`) cyclotomic ring `Z_8380417[X] / (X^256 + 1)`.
pub type MlDsaRing = CyclotomicPoly<256, 8_380_417>;

/// NIST FIPS 204 (`ML-DSA`) rank-`K` free module over [`MlDsaRing`].
pub type MlDsaModule<const K: usize> = ModuleVec<MlDsaRing, K>;

/// Modular multiplication `(a * b) mod q` without `u64` overflow.
fn mul_mod(a: u64, b: u64, q: u64) -> u64 {
    ((a as u128 * b as u128) % (q as u128)) as u64
}

/// Modular exponentiation `base^exp mod q`.
fn pow_mod(mut base: u64, mut exp: u64, q: u64) -> u64 {
    let mut acc = 1 % q;
    base %= q;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mul_mod(acc, base, q);
        }
        base = mul_mod(base, base, q);
        exp >>= 1;
    }
    acc
}

/// Modular multiplicative inverse `a^{-1} mod q` for prime `q` via Fermat's little theorem.
fn inv_mod_prime(a: u64, q: u64) -> u64 {
    pow_mod(a, q - 2, q)
}

/// Bit-reverse the lowest `bits` bits of `x`.
fn bit_reverse(mut x: usize, bits: u32) -> usize {
    let mut out = 0usize;
    for _ in 0..bits {
        out = (out << 1) | (x & 1);
        x >>= 1;
    }
    out
}

/// NIST FIPS 203 (`ML-KEM`) Number-Theoretic Transform domain over [`MlKemRing`].
///
/// Splits `Z_3329[X]/(X^256 + 1)` via 7 butterfly layers using the primitive
/// 256-th root of unity `ζ = 17` into 128 degree-2 quotient rings
/// `Z_3329[X]/(X^2 - ζ^{2·brv_7(i) + 1})`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MlKemNtt;

impl MlKemNtt {
    /// Prime modulus `q = 3329` (FIPS 203 §4.3).
    const Q: u64 = 3329;
    /// Primitive 256-th root of unity `ζ = 17 mod 3329`.
    const ZETA: u64 = 17;
}

impl NttDomain<MlKemRing> for MlKemNtt {
    type Ntt = Box<[u64]>;

    fn to_ntt(poly: &MlKemRing) -> Self::Ntt {
        let mut a = poly.coeffs().to_vec();
        let mut k = 0usize;
        let mut len = 128usize;
        while len >= 2 {
            let mut start = 0usize;
            while start < 256 {
                k += 1;
                let z = pow_mod(Self::ZETA, bit_reverse(k, 7) as u64, Self::Q);
                for j in start..(start + len) {
                    let rhs = a.get(j + len).copied().unwrap_or(0);
                    let lhs = a.get(j).copied().unwrap_or(0);
                    let t = mul_mod(z, rhs, Self::Q);
                    if let Some(slot) = a.get_mut(j + len) {
                        *slot = sub_mod(lhs, t, Self::Q);
                    }
                    if let Some(slot) = a.get_mut(j) {
                        *slot = add_mod(lhs, t, Self::Q);
                    }
                }
                start += 2 * len;
            }
            len >>= 1;
        }
        a.into_boxed_slice()
    }

    fn from_ntt(ntt: &Self::Ntt) -> MlKemRing {
        let mut a = ntt.to_vec();
        let mut len = 2usize;
        while len <= 128 {
            let mut k = 128 / len;
            let mut start = 0usize;
            while start < 256 {
                let z_inv = inv_mod_prime(
                    pow_mod(Self::ZETA, bit_reverse(k, 7) as u64, Self::Q),
                    Self::Q,
                );
                k += 1;
                for j in start..(start + len) {
                    let u = a.get(j).copied().unwrap_or(0);
                    let v = a.get(j + len).copied().unwrap_or(0);
                    if let Some(slot) = a.get_mut(j) {
                        *slot = add_mod(u, v, Self::Q);
                    }
                    if let Some(slot) = a.get_mut(j + len) {
                        *slot = mul_mod(sub_mod(u, v, Self::Q), z_inv, Self::Q);
                    }
                }
                start += 2 * len;
            }
            len <<= 1;
        }
        let inv_128 = inv_mod_prime(128, Self::Q);
        for c in &mut a {
            *c = mul_mod(*c, inv_128, Self::Q);
        }
        MlKemRing::from_coeffs(&a)
    }

    fn pointwise_mul(lhs: &Self::Ntt, rhs: &Self::Ntt) -> Self::Ntt {
        let mut out = vec![0_u64; 256];
        for m in 0..64 {
            let gamma = pow_mod(Self::ZETA, bit_reverse(64 + m, 7) as u64, Self::Q);
            let neg_gamma = neg_mod(gamma, Self::Q);
            for (pair_offset, factor) in [(0usize, gamma), (2usize, neg_gamma)] {
                let idx = 4 * m + pair_offset;
                let a0 = lhs.get(idx).copied().unwrap_or(0);
                let a1 = lhs.get(idx + 1).copied().unwrap_or(0);
                let b0 = rhs.get(idx).copied().unwrap_or(0);
                let b1 = rhs.get(idx + 1).copied().unwrap_or(0);
                let c0 = add_mod(
                    mul_mod(a0, b0, Self::Q),
                    mul_mod(mul_mod(a1, b1, Self::Q), factor, Self::Q),
                    Self::Q,
                );
                let c1 = add_mod(mul_mod(a0, b1, Self::Q), mul_mod(a1, b0, Self::Q), Self::Q);
                if let Some(slot) = out.get_mut(idx) {
                    *slot = c0;
                }
                if let Some(slot) = out.get_mut(idx + 1) {
                    *slot = c1;
                }
            }
        }
        out.into_boxed_slice()
    }
}

/// NIST FIPS 204 (`ML-DSA`) Number-Theoretic Transform domain over [`MlDsaRing`].
///
/// Splits `Z_8380417[X]/(X^256 + 1)` completely via 8 butterfly layers using
/// the primitive 512-th root of unity `ζ = 1753` into `Z_8380417^256`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MlDsaNtt;

impl MlDsaNtt {
    /// Prime modulus `q = 8_380_417` (FIPS 204 §7.5).
    const Q: u64 = 8_380_417;
    /// Primitive 512-th root of unity `ζ = 1753 mod 8_380_417`.
    const ZETA: u64 = 1753;
}

impl NttDomain<MlDsaRing> for MlDsaNtt {
    type Ntt = Box<[u64]>;

    fn to_ntt(poly: &MlDsaRing) -> Self::Ntt {
        let mut a = poly.coeffs().to_vec();
        let mut k = 0usize;
        let mut len = 128usize;
        while len >= 1 {
            let mut start = 0usize;
            while start < 256 {
                k += 1;
                let z = pow_mod(Self::ZETA, bit_reverse(k, 8) as u64, Self::Q);
                for j in start..(start + len) {
                    let rhs = a.get(j + len).copied().unwrap_or(0);
                    let lhs = a.get(j).copied().unwrap_or(0);
                    let t = mul_mod(z, rhs, Self::Q);
                    if let Some(slot) = a.get_mut(j + len) {
                        *slot = sub_mod(lhs, t, Self::Q);
                    }
                    if let Some(slot) = a.get_mut(j) {
                        *slot = add_mod(lhs, t, Self::Q);
                    }
                }
                start += 2 * len;
            }
            len >>= 1;
        }
        a.into_boxed_slice()
    }

    fn from_ntt(ntt: &Self::Ntt) -> MlDsaRing {
        let mut a = ntt.to_vec();
        let mut len = 1usize;
        while len <= 128 {
            let mut k = 128 / len;
            let mut start = 0usize;
            while start < 256 {
                let z_inv = inv_mod_prime(
                    pow_mod(Self::ZETA, bit_reverse(k, 8) as u64, Self::Q),
                    Self::Q,
                );
                k += 1;
                for j in start..(start + len) {
                    let u = a.get(j).copied().unwrap_or(0);
                    let v = a.get(j + len).copied().unwrap_or(0);
                    if let Some(slot) = a.get_mut(j) {
                        *slot = add_mod(u, v, Self::Q);
                    }
                    if let Some(slot) = a.get_mut(j + len) {
                        *slot = mul_mod(sub_mod(u, v, Self::Q), z_inv, Self::Q);
                    }
                }
                start += 2 * len;
            }
            len <<= 1;
        }
        let inv_256 = inv_mod_prime(256, Self::Q);
        for c in &mut a {
            *c = mul_mod(*c, inv_256, Self::Q);
        }
        MlDsaRing::from_coeffs(&a)
    }

    fn pointwise_mul(lhs: &Self::Ntt, rhs: &Self::Ntt) -> Self::Ntt {
        lhs.iter()
            .zip(rhs.iter())
            .map(|(&a, &b)| mul_mod(a, b, Self::Q))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }
}

#[cfg(test)]
mod tests {
    use rings_algebra::laws::assert_commutative_ring_laws;
    use rings_algebra::laws::assert_free_module_laws;
    use rings_algebra::laws::assert_module_action_laws;
    use rings_algebra::laws::assert_normed_ring_laws;
    use rings_algebra::laws::assert_ntt_isomorphism_laws;
    use rings_algebra::CyclotomicRing;
    use rings_algebra::NormedRing;
    use rings_algebra::One;
    use rings_algebra::Zero;

    use super::*;

    fn sparse_poly<const N: usize, const Q: u64>(terms: &[(usize, u64)]) -> CyclotomicPoly<N, Q> {
        let mut coeffs = vec![0_u64; N];
        for &(deg, val) in terms {
            coeffs[deg] = val % Q;
        }
        CyclotomicPoly::from_coeffs(&coeffs)
    }

    #[test]
    fn ml_kem_ring_and_module_satisfy_algebraic_laws() {
        let zero = MlKemRing::zero();
        let one = MlKemRing::one();
        let x = sparse_poly::<256, 3329>(&[(1, 1)]);
        let small = sparse_poly::<256, 3329>(&[(0, 2), (7, 3328), (255, 5)]);
        let neg_wrap = sparse_poly::<256, 3329>(&[(255, 1)]);

        // X^255 * X = X^256 = -1 in Z_3329[X]/(X^256 + 1).
        assert_eq!(neg_wrap.clone() * x.clone(), -MlKemRing::one());
        // Centered infinity norm of -1 (3328 mod 3329) is 1.
        assert_eq!((-MlKemRing::one()).infinity_norm(), 1);
        assert_eq!(small.infinity_norm(), 5);

        let scalars = [zero, one, x.clone(), small.clone()];
        assert_commutative_ring_laws(&scalars);
        assert_normed_ring_laws(&scalars);
        assert_ntt_isomorphism_laws::<MlKemRing, MlKemNtt>(&scalars);

        let v0 = MlKemModule::<3>::zero();
        let v1 = MlKemModule::<3>::from_entries([MlKemRing::one(), x.clone(), MlKemRing::zero()]);
        let v2 = MlKemModule::<3>::from_entries([small.clone(), neg_wrap, MlKemRing::one()]);
        let elements = [v0, v1, v2];

        assert_module_action_laws(&scalars, &elements);
        assert_free_module_laws(&scalars, &elements);
    }

    #[test]
    fn ml_dsa_ring_and_module_satisfy_algebraic_laws() {
        let zero = MlDsaRing::zero();
        let one = MlDsaRing::one();
        let x = sparse_poly::<256, 8_380_417>(&[(1, 1)]);
        let small = sparse_poly::<256, 8_380_417>(&[(0, 17), (13, 8_380_410), (255, 3)]);
        let neg_wrap = sparse_poly::<256, 8_380_417>(&[(255, 1)]);

        assert_eq!(neg_wrap.clone() * x.clone(), -MlDsaRing::one());
        assert_eq!((-MlDsaRing::one()).infinity_norm(), 1);
        assert_eq!(small.infinity_norm(), 17);

        let scalars = [zero, one, x.clone(), small.clone()];
        assert_commutative_ring_laws(&scalars);
        assert_normed_ring_laws(&scalars);
        assert_ntt_isomorphism_laws::<MlDsaRing, MlDsaNtt>(&scalars);

        let v0 = MlDsaModule::<4>::zero();
        let v1 = MlDsaModule::<4>::from_entries([
            MlDsaRing::one(),
            x.clone(),
            MlDsaRing::zero(),
            neg_wrap.clone(),
        ]);
        let v2 =
            MlDsaModule::<4>::from_entries([small.clone(), MlDsaRing::zero(), MlDsaRing::one(), x]);
        let elements = [v0, v1, v2];

        assert_module_action_laws(&scalars, &elements);
        assert_free_module_laws(&scalars, &elements);
    }
}
