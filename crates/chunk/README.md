# rings-chunk

`rings-chunk` provides bounded transport-layer payload chunking, wire framing, progress tracking, and adversarial-safe reassembly for Rings.

It sits below `rings-core` and depends only on `rings-codec`, `rings-identity`, and `rings-transport`, so framing and reassembly logic can be tested, audited, or reused independently of Chord DHT, Swarm, and storage layers.

## Module Layout

- `Chunk`, `ChunkMeta`, `Framing`, `WireReserves` (re-exported from `framing`): chunk frame encoding/decoding, lazy zero-copy payload splitting (`Chunk::stream`), and wire overhead reservation.
- `MessageReassembler`, `ReassemblyOutcome`, `ReassemblyRejection` (re-exported from `reassembly`): bounded, memory-capped reassembly state machine enforcing first-chunk admission, duplicate/out-of-order handling, expiry, and bounded tombstone tracking.
- `ReassemblyLimits` (re-exported from `limits`): production and constrained reassembly byte, slot, and message-id limits.
- `progress` (internal): per-message rate-floor and grace-window liveness accounting so throttled honest senders are not prematurely evicted while stalled streams are bounded.
- `consts`: framing overhead constants (`MAX_CHUNK_ENVELOPE_OVERHEAD`, `LINK_AEAD_OVERHEAD`).
- `error`: `Error` and `Result` types for chunk serialization, framing, and reassembly failures.

## Dependency Boundaries

- Direct workspace dependencies: `rings-codec`, `rings-identity`, `rings-transport` (`rings-transport` depends transitively on `rings-runtime`).
- Zero dependency on `rings-core`, `rings-node`, or `rings-storage`.

## Features

- `default`: enables `std`.
- `std`: standard native target support (UUID v4 + serde support is unconditional).
- `wasm`: enables `rings-identity/wasm`, `rings-identity/wasm-uuid`, and `uuid/wasm-bindgen` for `wasm32-unknown-unknown`.
- `dummy`: enables `std` and `rings-identity/dummy` for deterministic simulation harnesses.

## Build and Test

```sh
cargo test -p rings-chunk --lib
cargo check --target wasm32-unknown-unknown -p rings-chunk --no-default-features --features wasm
```
