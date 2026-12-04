//! Hybrid KEM-Sphinx cells of the onion Kleisli loop (#834 Phase 2a, #840, #1404).
//!
//! Every edge of a loop of class `b` carries one fixed-width cell (#834 D6, D6''; #1404),
//!
//! ```text
//! cell = B ‖ γ ‖ y           |B| = Ĥ·L, |γ| = 16, |y| = C_b = b - |χ| - F
//!        └── χ ─┘            Ĥ = MAX_ONION_LOOP_HOPS = 14, K = 1121, M = 205, L = K + M = 1326,
//!                            |χ| = 18580, F = 0
//! ```
//!
//! where the hybrid post-quantum KEM-Sphinx header `χ = (B, γ)` routes the cell ([`header`]) using
//! per-hop `Secp256k1MlKem768` capsules (`1,121` B) and uniform `205`-byte routing layers (`M`),
//! and the carry slot `y` transports one segment value under nested AEZ layers ([`carry`]);
//! [`cell`] parses a received string into `(b, χ, y)` with `b` its observed length, the only source
//! of `b`.
//!
//! Laws (discharged by `tests`, one module per law):
//!
//! - **Header correctness** (Prop. header correctness). For `1 <= H <= Ĥ` and every position
//!   `1 <= i <= H`, `i = H` (the guard facing the client, D6') included, `peel_i` under hop `i`'s
//!   hybrid KEM decapsulation key yields `λ_i`, every `γ_i` verifies, and the client receives its
//!   tag `t_⋄ = γ_{H+1}`.
//! - **Class binding** (#834 H1). `γ_i` covers the class `b`, so a cell relabelled to another
//!   class fails `γ` at the next honest hop.
//! - **L5' lengths.** `|χ_i| = |χ|` and `|y_i| = C_b` at every position and for every `H`: the
//!   lengths are functions of the class `b` alone, never of `H` or `i`.
//! - **L8 unlinkability.** `χ_i != χ_{i+1}` and `y_{i-1} != y_i` on every edge, and a one-bit change
//!   anywhere in a segment's carry makes the consumer reject the whole value.
//! - **D7 seeds.** Derived keys equal their HKDF definition, and a key with a zero AEZ subkey is
//!   detected, so the client re-draws the segment seed.

use hkdf::Hkdf;
use hkdf::HkdfExtract;
use sha2::Sha256;
use zeroize::Zeroize;
use zeroize::Zeroizing;

pub(crate) mod builder;
pub(crate) mod carry;
pub(crate) mod cell;
pub(crate) mod class;
pub(crate) mod header;
pub(crate) mod layer;
pub(crate) mod seed;
#[cfg(test)]
mod tests;

/// `target <- target xor mask`, bytewise over the common prefix of the two streams.
fn xor_in_place<'a, 'b>(
    target: impl IntoIterator<Item = &'a mut u8>,
    mask: impl IntoIterator<Item = &'b u8>,
) {
    target
        .into_iter()
        .zip(mask)
        .for_each(|(byte, mask)| *byte ^= mask);
}

/// `HKDF-Expand(PRK, info₁ ‖ ... ‖ infoₙ)[0, N)`, zeroized on drop.
fn hkdf_expand<const N: usize>(kdf: &Hkdf<Sha256>, info: &[&[u8]]) -> Zeroizing<[u8; N]> {
    const { assert!(N <= 255 * 32) };
    let mut okm = Zeroizing::new([0_u8; N]);
    let _ = kdf.expand_multi_info(info, okm.as_mut_slice());
    okm
}

/// `HKDF-Extract(salt, ikm₁ ‖ ... ‖ ikmₙ)`, with the pseudorandom key wiped at once.
fn hkdf_extract(salt: &[u8], ikm: &[&[u8]]) -> Hkdf<Sha256> {
    let mut extract = HkdfExtract::<Sha256>::new(Some(salt));
    ikm.iter().for_each(|part| extract.input_ikm(part));
    let (mut prk, kdf) = extract.finalize();
    prk.zeroize();
    kdf
}
