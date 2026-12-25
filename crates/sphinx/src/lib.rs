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

#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

use hkdf::Hkdf;
use hkdf::HkdfExtract;
use sha2::Sha256;
use zeroize::Zeroize;
use zeroize::Zeroizing;

pub mod builder;
pub mod carry;
pub mod cell;
pub mod class;
pub mod error;
pub mod expiry;
pub mod header;
pub mod layer;
pub mod loop_shape;
pub mod seed;
pub mod signature;
#[cfg(test)]
mod tests;
pub mod types;

pub use error::Error;
pub use error::Result;
pub use expiry::OnionExpiry;
pub use expiry::ONION_ADMISSION_WINDOW_MS;
pub use expiry::ONION_EXPIRY_OFFSET_MS;
pub use expiry::ONION_EXPIRY_QUANTUM_MS;
pub use loop_shape::OnionLoop;
pub use loop_shape::OnionLoopRole;
pub use loop_shape::OnionLoopShape;
pub use loop_shape::OnionPipelineSymbols;
pub use loop_shape::MAX_ONION_LOOP_HOPS;
pub use loop_shape::MAX_ONION_LOOP_SYMBOLS;
pub use loop_shape::ONION_SEGMENT_RELAYS;
pub use signature::OnionBackendName;
pub use signature::OnionInvokeShape;
pub use signature::OnionLatencyClass;
pub use signature::OnionServiceName;
pub use signature::OnionShape;
pub use signature::OnionSymbol;
pub use signature::OnionWidthClass;
pub use signature::ONION_BACKEND_NAME_MAX_BYTES;
pub use types::OnionProcessEpoch;
pub use types::OnionProcessEpochCell;
pub use types::OnionReplayNonce;
pub use types::OnionRouteHop;

/// `target <- target xor mask`, bytewise over the common prefix of the two streams.
pub(crate) fn xor_in_place<'a, 'b>(
    target: impl IntoIterator<Item = &'a mut u8>,
    mask: impl IntoIterator<Item = &'b u8>,
) {
    target
        .into_iter()
        .zip(mask)
        .for_each(|(byte, mask)| *byte ^= mask);
}

/// `HKDF-Expand(PRK, info₁ ‖ ... ‖ infoₙ)[0, N)`, zeroized on drop.
pub(crate) fn hkdf_expand<const N: usize>(
    kdf: &Hkdf<Sha256>,
    info: &[&[u8]],
) -> Zeroizing<[u8; N]> {
    const { assert!(N <= 255 * 32) };
    let mut okm = Zeroizing::new([0_u8; N]);
    let _ = kdf.expand_multi_info(info, okm.as_mut_slice());
    okm
}

/// `HKDF-Extract(salt, ikm₁ ‖ ... ‖ ikmₙ)`, with the pseudorandom key wiped at once.
pub(crate) fn hkdf_extract(salt: &[u8], ikm: &[&[u8]]) -> Hkdf<Sha256> {
    let mut extract = HkdfExtract::<Sha256>::new(Some(salt));
    ikm.iter().for_each(|part| extract.input_ikm(part));
    let (mut prk, kdf) = extract.finalize();
    prk.zeroize();
    kdf
}
