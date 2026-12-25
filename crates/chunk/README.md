# rings-chunk

`rings-chunk` provides bounded transport-layer payload chunking, wire framing, progress tracking, and adversarial-safe reassembly for Rings.

It sits below `rings-core` and depends only on `rings-codec`, `rings-runtime`, and `rings-transport`, so framing and reassembly logic can be tested, audited, or reused independently of Chord DHT, Swarm, and identity layers.

## Module Layout

- `framing`: chunk frame encoding/decoding (`Chunk`, `ChunkList`, `ChunkStream`), `FrameOverhead`, and payload splitting/sizing plans.
- `reassembly`: bounded, memory-capped reassembly state machine (`ChunkReassembler`, `ReassemblyOutcome`, `ReassemblyError`) enforcing first-chunk admission, duplicate/out-of-order handling, expiry, and bounded tombstone tracking.
- `limits`: production and constrained reassembly capacity limits (`ReassemblyLimits`, `DEFAULT_REASSEMBLY_LIMITS`).
- `progress`: per-message rate-floor and grace-window liveness accounting so throttled honest senders are not prematurely evicted while stalled streams are bounded.
- `consts`: framing overhead constants (`MAX_CHUNK_ENVELOPE_OVERHEAD`, `LINK_AEAD_OVERHEAD`).
- `error`: `Error` and `Result` types for chunk serialization, framing, and reassembly failures.

## Dependency Boundaries

- Allowed workspace dependencies: `rings-codec`, `rings-runtime`, `rings-transport`.
- Zero dependency on `rings-core`, `rings-node`, `rings-identity`, or `rings-storage`.

## Features

- `default`: enables `std`.
- `std`: enables `rings-runtime/tokio`.
- `wasm`: enables `rings-runtime/browser` and `uuid/wasm-bindgen` for `wasm32-unknown-unknown`.
- `dummy`: enables deterministic simulation support.

## Build and Test

```sh
cargo test -p rings-chunk --lib
cargo check --target wasm32-unknown-unknown -p rings-chunk --no-default-features --features wasm
```
