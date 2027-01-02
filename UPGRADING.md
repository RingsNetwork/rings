# Upgrading to Rings 1.1

This document describes the `1.1.0` coordinated wire-9 cutover from `1.0.x` (`WIRE_VERSION = 8`)
and the `1.0.0` baseline contracts.

## Release 1.1.1

This patch release is wire-compatible with `1.1.0` (`WIRE_VERSION = 9`) and replaces full-carrier
reverse `AdditiveRepair` pushes on symmetric edges with a reverse `EntrySync::ReconcileSketch`
so concurrent writes on hot `AffineStorage` carriers converge via element-level `DeltaRepair`s
(#1467, #1470). Nodes running `1.1.1` interoperate cleanly with `1.1.0` peers with no coordinated
cutover required. All published Rust crates use version `1.1.1`.

## Release 1.1.0

This release cuts over the overlay wire protocol from `WIRE_VERSION = 8` to `WIRE_VERSION = 9` to
support element-level delta sync (`EntryDeltaSummary`, `EntryReconcileDeltaRequest`,
`StorageSyncPurpose::DeltaRepair`, and `EntrySync::DeltaReverseOffer`) for `AffineStorage` RIBLT
anti-entropy (#1467, #1468). Because `PeerWireVersion::ensure_compatible` requires an exact wire
version match, `1.1.0` (wire 9) nodes do not connect to `1.0.x` (wire 8) peers; upgrade seeds,
native nodes, and browser clients together. All published Rust crates use version `1.1.0`.

## Release 1.0.0

This release introduces post-quantum root accounts, hybrid session signatures and KEM keys,
multi-step connection handshakes, KEM-Sphinx onion headers, sealed mail, and stateless TURN
tickets. It also fixes retained E2E key selection during rotation, link-key installation racing
with connection retirement, and premature TURN ticket-key retirement. All published Rust crates
use version `1.0.0`.

## Current Contracts

- **Wire framing (`WIRE_VERSION = 9`).** Every frame and handshake payload opens with the fixed
  header `"RINGS\0" ‖ wire_version` (`u16` big-endian). Nodes accept only their own `WIRE_VERSION`
  (`9`) and refuse any other version before body decode with
  `Error::IncompatibleWireVersion` (JSON-RPC error `210`). There is no multi-version negotiation:
  any future wire-version bump is a coordinated cutover. Binary `postcard` serialization of
  `Did` (`[u8; 20]`) and `PublicKey<SIZE>`
   (`[u8; SIZE]`), compact `PacketRoute` / `PacketSlots` elision in `WirePayload` (eliding duplicate
   delegation/timestamps on initial/1-hop frames and redundant `destination`/`next_hop` DIDs),
   unified `EntryQuery` / `EntryMutate` / `EntrySync` / `RelayCustodyRoute` storage & relay-custody
   messages, native `Message::App(AppMessage)`, and generalized multi-step binary handshake frames
   (`Message::Connect(ConnectNode)` carrying `(ConnectStep, Bytes)`) are cut over without legacy
   disk-format or text-SDP shims: under the `RecordAuthority` decode law, non-authoritative local
   stores (`Disposable`, `DurableCache`, and `Retained`, including `dht-removals` and `relay-inbox`)
   intentionally retire undecodable records on read. Native file stores recognize only the new
   SHA-256 record filenames; old SHA-1 records and their presence markers are ignored, including
   in authoritative stores. This wire format also carries the world-facing onion
  service symbol `udp` and its length-prefixed session codec (`OnionUdpClientFrame` /
  `OnionUdpServerFrame`), so `udp` exit registrations and `onion::udp` sessions interoperate only
  between matching `WIRE_VERSION = 8` nodes.
- **Delegation verification and key binding.**
  - `DelegateeKey` deserialization and `FromStr` verify the 128-byte session seed against the
    delegation's hybrid signing public key, KEM commitment, delegatee identity, and delegator
    signature. Previous serialized classical session keys are not accepted.
  - `Delegation` verification enforces both ends of the validity window
    `[ts_ms - 3000 ms, ts_ms + ttl_ms]` under both initial (`Verify`) and cached (`Established`)
    authorization checks, rejecting post-dated delegations with `Error::DelegationNotYetValid`.
- **Standalone layered crates & Rust API changes.**
  - `rings-identity`, `rings-chunk`, `rings-storage`, and `rings-sphinx` are extracted as
    standalone workspace crates with zero dependency on `rings-core` or `rings-node` (while
    `rings-core` continues to re-export `did`, `delegation`, `chunk`, `storage`, and `utils` for
    compatibility).
  - `KvStorageInterface` and `KvStorageScan` (now defined in `rings-storage` and re-exported at
    `rings_core::storage`) return `rings_storage::Result<T>` (`rings_storage::Error`) instead of
    `rings_core::error::Result<T>`. Custom storage implementations must update their method
    return types accordingly; `rings_core::error::Error` implements `From<rings_storage::Error>`.
  - `rings-rpc` and `rings-tui` no longer depend on `rings-core`. Conversions from
    `SwarmInspect`, `StorageInspect`, and `ConnectionInspect` into RPC DTOs are now exposed as
    `rings_node::{swarm_info, storage_info, peer_info}` instead of `From<*Inspect>` impls on
    `rings-rpc` types.
  - `DelegatorAuthorization::Established` now requires an opaque `EstablishedDelegation` witness
    minted by `Delegation::establish_authorization_at`.
- **C FFI ABI (`crates/node/include/rings.h`).**
  `rings_node_new_provider_with_callback` takes an explicit capacity/written-length signer callback:
  `size_t (*signer)(const char *proof, char *out, size_t out_cap)` (`out_cap = 7856`). The callback
  writes the exact signature length for `account_type` (`65` for `eip191`/`secp256k1`/`bip137`,
  `64` for `ed25519`/`secp256r1`, `96` for `bls12-381`, `2420` for `ml-dsa-44`, `7856` for
  `slh-dsa-sha2-128s`) into `out` and returns the byte count written (`0` on failure).
- **JSON-RPC client (`rings-rpc`).**
  `rings_rpc::jsonrpc::Client::connect_with_did` returns `Result<ConnectWithDidResponse>` (matching
  `Method::ConnectWithDid`), rather than `Result<ConnectWithSeedResponse>`.
- **Control API and extension protocols.**
  - The legacy internal `/ws` WebSocket route is removed; applications register pure
    `Protocol::step` state machines paired with namespace-scoped `Interpret` shells on `Provider`.
  - Authenticated HTTP/JSON-RPC routes require `Authorization: Bearer <token>` (`api-token` next to
    `config.yaml`), and browser callers must be allowlisted via `api_allowed_origins` /
    `--api-allowed-origin`.

## Operator Cutover Checklist

1. **Cut over all overlay peers to `WIRE_VERSION = 9`.** Verify a remote seed's
   wire version via `nodeDid` (`"wire_version": 9`) before connecting; other wire versions are
   refused with JSON-RPC error `210`. Start native and browser participants with fresh persistent
   storage namespaces, including `transaction-replay`. Sender sequence leases and receiver windows
   from the previous deployment are not preserved across this cutover. Reusing a browser's old
   replay window while resetting a native sender can reject its new messages as `Stale` or `Fork`.
2. **Verify `config.yaml` fields.**
   - Remove deprecated keys (`ecdsa_key`, `session_manager`, `onion_http_proxy_service`,
     `max_circuits`, `max_streams_per_circuit`); `config.yaml` rejects unknown fields.
   - Ensure the eight required top-level fields (`network_id`, `delegatee_key`, `internal_api_port`,
     `external_api_addr`, `endpoint_url`, `stabilize_interval`, `data_storage`, `measure_storage`)
     are present. `ice_servers` is optional (defaulting to empty) and mutually exclusive with a
     tagged `network:` section; malformed `ice_servers` or legacy `turn://...?pubkey=` entries fail
     closed at startup instead of logging a warning and starting without traversal servers.
     Use the current TURN `?kem=` configuration and mint fresh credentials.
   - Storage CLI overrides map to `data_storage.path` (`~/.rings/data`) and
     `data_storage.capacity` (`200000000`).
3. **Choose a delegation rotation mode.**
   - *Online in-process renewal:* set `delegator_key: /path/to/ecdsa_key` (`0600`) in `config.yaml`
     so `rings run` renews `delegatee_key` automatically before the signing horizon (`expires_at_ms - 25 s`)
     without restarting, and monitor `session_key.rotation_succeeded_total` /
     `rotation_failed_total` via `GET /status?view=observability`.
   - *Offline issuance:* keep `delegator_key` unset, mint a fresh `delegatee_key` with
     `rings new-delegation` before the horizon, and restart `rings run`.
4. **Update C FFI and Rust RPC callers.**
   - Update C/Python/Swift/Kotlin FFI signer callbacks to accept `(proof, out, out_cap)` and return
     the written signature byte count.
   - Update Rust callers binding the return type of `rings_rpc::jsonrpc::Client::connect_with_did`
     to `ConnectWithDidResponse`.
5. **Published Cargo crates.**
   All 19 published workspace crates (`rings-derive`, `rings-algebra`, `rings-codec`, `rings-crypto`,
   `rings-measure`, `rings-runtime`, `rings-aez`, `rings-network-policy`, `rings-dns-relay`,
   `rings-tun`, `rings-webview`, `rings-transport`, `rings-core`, `rings-turn`, `rings-rpc`,
   `rings-node`, `rings-turn-service`, `rings-tui`, `rings-cli`) publish in topological dependency
   order at matching workspace versions.
