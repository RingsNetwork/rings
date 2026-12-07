# rings-crypto

`rings-crypto` provides the pure cryptographic primitives used across Rings, separated from the DHT, transport, and storage runtime in `rings-core`.

## Module Layering

Internal dependencies form a strict DAG with zero cycles:

- `types` and `hash`: algorithm-neutral key-byte containers (`PublicKey`, `BoxedPublicKey`, `PublicKeyAddress`, `HashStr`) and domain-separated hash/address helpers (`keccak256`, `domain_separated_address`).
- `ecc`: classical elliptic-curve groups, prime-order carriers (`rings-algebra` `AbelianGroup` / `Field` / `Module`), ElGamal group and AEAD encryption, and classical signature schemes (`secp256k1`, `eip191`, `bip137`, `ed25519`, `secp256r1`, `bls`).
- `lattice`: algebraic cyclotomic ring and free-module carriers (`MlKemNtt` for NIST FIPS 203, `MlDsaNtt` for NIST FIPS 204) and pure `ML-DSA-44` hedged signatures, with zero dependency on `ecc`.
- `slh_dsa`: NIST FIPS 205 stateless hash-based signatures (`SLH-DSA-SHA2-128s`), with zero dependency on `ecc` or `lattice`.
- `hybrid`: classical + post-quantum combiners composing `ecc` and `lattice`:
  - `Secp256k1MlKem768`: hybrid KEM and KEM-AEAD (`ChaCha20-Poly1305`) with composite public-key digest binding.
  - `Secp256k1MlDsa44`: hybrid hedged signatures binding both classical and ML-DSA-44 verification keys.
- `entropy`: `SystemEntropy` CSPRNG adapter plus an optional `entropy-override` feature for deterministic simulation replay.
- `base58_check`: checked Base58 decoding without upstream panics.
- `error`: unified `CryptoError` and `Result` taxonomy (wrapped by `rings_core::error::Error::Crypto`).

## Features

- `default`: enables `std` and `curve-ristretto255`.
- `std`: standard library support.
- `curve-ristretto255`: enables the Ristretto255 ElGamal group adapter.
- `wasm`: enables `wasm32-unknown-unknown` randomness support (`getrandom/wasm_js`).
- `entropy-override`: exposes deterministic entropy injection for simulation tests.

## Build and Test

```sh
cargo test -p rings-crypto
```
