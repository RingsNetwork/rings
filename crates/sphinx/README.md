# rings-sphinx

`rings-sphinx` implements Rings' standalone hybrid post-quantum KEM-Sphinx packet format, nested AEZ carry layers, guard-closed loop shapes, and closed onion symbol signatures.

It depends only on `rings-identity`, `rings-crypto`, and `rings-aez`, with zero dependency on `rings-core` or `rings-node`. Admission is parameterized over caller-supplied charge (`T`) and admission-proof (`P`) tokens (`Charged<C, T>` -> `OnionAdmittedCell<P>` via `admit_with`), so host layers (such as `rings-node`) bind `T` and `P` to private affine types that enforce charging, expiry, epoch, and replay policy at the type boundary.

## Module Layout

- `header`: hybrid post-quantum KEM-Sphinx headers (`OnionHeader`, `OnionCompactHeader`, `OnionHeaderRoute`, `OnionLoopTag`) using per-hop `Secp256k1MlKem768` capsules (`1,121` B) and uniform `205`-byte routing layers, with in-place multi-key peeling.
- `layer`: uniform routing layer encoding/decoding (`OnionLayer`, `OnionLayerHead`, `OnionApplication`, `OnionArguments`).
- `carry`: fixed-width segment carry slot (`y`) sealed and deciphered in place under nested `rings-aez` layers.
- `seed`: HKDF-SHA256 segment and carry key derivation (`OnionSegmentSeed`, `OnionCarrySeed`, `OnionCarryKey`) with weak-key detection and zeroize-on-drop.
- `cell`: fixed-width `OnionCell` parser/builder, `OnionPeeledCell`, `OnionAdmittedCell`, `OnionSurb`, `OnionCreditSurb`, and generic `Charged<C, T>`.
- `builder`: client loop and `2`-hop compact SURB builders (`build_loop`, `build_surb`, `OnionBuiltLoop`, `OnionReplyKey`).
- `class`: discrete cell width classes (`OnionLoopClass`).
- `loop_shape`: guard-closed loop grammar (`OnionLoop`, `OnionLoopShape`, `OnionPipelineSymbols`, `ONION_SEGMENT_RELAYS`, `MAX_ONION_LOOP_HOPS`).
- `signature`: closed symbol signature table (`OnionShape`, `OnionInvokeShape`, `OnionServiceName`, `OnionBackendName`, `OnionWidthClass`, `OnionLatencyClass`).
- `expiry`: quantised expiry grid (`OnionExpiry`, `ONION_EXPIRY_QUANTUM_MS`, `ONION_EXPIRY_OFFSET_MS`, `ONION_ADMISSION_WINDOW_MS`).
- `types`: shared hop/epoch/nonce primitives (`OnionRouteHop`, `OnionProcessEpoch`, `OnionProcessEpochCell`, `OnionReplayNonce`).
- `error`: `Error` and `Result` types for signature validation and loop-shape bounds.

## Dependency Boundaries

- Allowed workspace dependencies: `rings-aez`, `rings-crypto`, `rings-identity`.
- Zero dependency on `rings-core`, `rings-node`, `rings-storage`, or `rings-transport`.

## Features

- `default`: no optional features required; builds on both native and `wasm32-unknown-unknown`.
- `test-helpers`: exposes `OnionSurb::full_for_test` for downstream SURB-pool unit tests.

## Build and Test

```sh
cargo test -p rings-sphinx --lib
cargo check --target wasm32-unknown-unknown -p rings-sphinx
```
