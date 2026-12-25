# rings-identity

`rings-identity` provides account identity, DID ring arithmetic, post-quantum hybrid delegation verification, domain-separated message signing, and injectable clock/entropy primitives for Rings.

It sits directly on `rings-algebra` and `rings-crypto`, below `rings-core`, so standalone services (such as `rings-turn` or custom verifiers) can verify accounts, delegations, and signatures without pulling in Chord DHT, Swarm, or WebRTC transport layers.

## Module Layout

- `did`: 160-bit Chord ring identifier (`Did`), modular ring distance, interval membership, and `rings-algebra` group/order implementations.
- `keys`: account-signing keys (`SigningSecretKey`), explicit verification keys (`VerificationPublicKey`), and domain-separated DID derivation across classical and post-quantum schemes.
- `delegation`: `DelegationBuilder`, `Delegation`, `DelegateeKey`, `Account`, digest computation, and post-quantum hybrid delegation proofs (`Secp256k1MlDsa44`, `SLH-DSA`).
- `signing`: domain-separated message signing, verification, and timestamp liveness checks (`MessageSigner`, `MessageVerification`, `is_proof_stamp_live_at`, `is_live_with_delegation_at`).
- `consts`: shared identity and timestamp-tolerance constants (`TS_OFFSET_TOLERANCE_MS`, delegation TTL defaults).
- `utils`: injectable `Clock` / `SystemClock` / `SharedClock`, `Entropy` / `SystemEntropy` / `SharedRng`, epoch helpers, and `sim_hooks::SimHookGuard` for deterministic simulation harnesses.
- `error`: unified `Error` and `Result` types for identity, key, delegation, and verification failures.

## Dependency Boundaries

- Allowed workspace dependencies: `rings-algebra`, `rings-codec`, `rings-crypto`, `rings-derive`.
- Zero dependency on `rings-core`, `rings-node`, `rings-storage`, or `rings-transport`.

## Features

- `default`: enables `std`, `uuid`, and `curve-ristretto255`.
- `std`: standard library support.
- `uuid`: enables `uuid` v4 generation helpers and simulation UUID hooks.
- `curve-ristretto255`: forwards `rings-crypto/curve-ristretto255`.
- `wasm`: enables `wasm32-unknown-unknown` support (`rings-crypto/wasm`, `rings-derive/wasm`, `js-sys`, `web-sys`).
- `wasm-uuid`: enables `uuid/wasm-bindgen` for browser targets.
- `dummy`: enables deterministic simulation hook integration.
- `test-helpers`: exposes deterministic key/delegation constructors for downstream crate tests.

## Build and Test

```sh
cargo test -p rings-identity --lib
cargo check --target wasm32-unknown-unknown -p rings-identity --no-default-features --features wasm
```
