# rings-storage

`rings-storage` provides the key-value storage traits, durability/authority lattice, and native, browser, in-memory, and crash-simulation backends for Rings.

It sits below `rings-core` and depends only on `rings-codec` and `rings-runtime`, allowing storage durability laws, crash recovery, and backend adapters to be developed and verified independently of DHT or networking code.

## Module Layout

- `lib.rs`: `KvStorageInterface`, `KvStorageScan`, `ScannedRecord`, `UndecodableRecord`, and the `RecordAuthority` lattice (`Disposable`, `DurableCache`, `Retained`, `Authoritative`) defining decode, budget, durability, and presence laws.
- `file`: native `FileStorage` with atomic write-through renames, directory sync (`fsync` / `MoveFileExW`), file locking, group-commit batching, and presence witnesses for authoritative stores.
- `idb`: browser `IdbStorage` backed by IndexedDB with strict durability transactions, row/byte budgets, and schema-safe scanning (enabled under `wasm` on `wasm32`).
- `memory`: bounded and unbounded in-memory `MemStorage` adapter.
- `crash`: deterministic `SimCrashStorage` interpreting the same `put_plan` / `remove_plan` steps as `FileStorage` for crash-consistency testing (enabled under `test`, `dummy`, or `test-helpers`).
- `js_value`: typed `JsValue` serialization/deserialization helpers for browser storage (enabled under `wasm` on `wasm32`).
- `error`: unified storage `Error` and `Result` types.

## Dependency Boundaries

- Allowed workspace dependencies: `rings-codec`, `rings-runtime`.
- Zero dependency on `rings-core`, `rings-node`, `rings-identity`, or `rings-transport`.

## Features

- `default`: enables `std`.
- `std`: enables `rings-runtime/tokio` and native `FileStorage`.
- `wasm`: enables `IdbStorage`, `js_value`, `rings-runtime/browser`, and `web-sys` IndexedDB bindings on `wasm32-unknown-unknown`.
- `dummy`: enables `SimCrashStorage` for deterministic simulation harnesses.
- `test-helpers`: enables `SimCrashStorage`, `file::test_root::TempRoot`, and `Arc<S>` blanket impls of `KvStorageInterface` / `KvStorageScan` for downstream crate tests.

## Build and Test

```sh
cargo test -p rings-storage --lib
cargo check --target wasm32-unknown-unknown -p rings-storage --no-default-features --features wasm
```
