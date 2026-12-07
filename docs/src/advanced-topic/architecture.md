# Architecture

The Rings Network architecture is organized into six decoupled layers across native, browser
(WebAssembly), and C FFI targets.

#### Runtime Layer

The design goal of Rings Network is to enable nodes to run across browsers, desktop/server OSes
(Linux, macOS, Windows), and host languages via C FFI. Platform task execution (`Spawner`,
`TaskSet`, timers, and `MaybeSendSync`) is isolated inside `crates/runtime` over Tokio on native
targets and `wasm-bindgen-futures` / `web-sys` / `js-sys` in browsers, leaving `rings-core`
independent of specific OS executors or WebRTC libraries.

#### Transport Layer

Peer connectivity is decoupled from `rings-core` behind `TransportInterface`,
`ConnectionInterface`, and `NetworkConfigDescriptor` (`crates/transport` and
`network: { kind, params }` in `config.yaml`). The default backend uses WebRTC (`webrtc = 0.17.3`
on native, `RTCPeerConnection` in browsers) with STUN, UDP/TCP TURN (the built-in `turn_tcp` TURN-over-TCP/TLS bridge over TCP/TLS
for UDP-blocked networks), and a generalized `0`–`8` step binary `HandshakeStep` exchange. Every
link multiplexes three ordered, credit-flow-controlled lanes (`DhtControl`, `Storage`, `Application`), and wire frames use Postcard
(`rings-codec`, `WIRE_VERSION = 8`) with bounded static-dictionary LZ4 compression for DHT control
and storage payloads, 1-RTT `Secp256k1MlKem768` link encryption with responder key confirmation,
and sub-signature link fragmentation (`55 B` overhead). See [Transport Abstraction](transport.md) and
[Wire Protocol & LZ4 Compression](wire-protocol.md).

#### Network Layer

Rings is a structured peer-to-peer network built on a range-proved Chord DHT (`crates/core`):
`K = 4` successor lists, 160-bit finger tables, non-transitive multi-predecessor & passive
gap-bridge hints, voluntary `Leave` with carrier handoff, authenticated CRDT data topics,
chain-replicated relay inboxes, and destination-scoped transaction replay protection.

#### Privacy Layer

The network layer serves as the authenticated communication layer: it routes by DID using signed
envelopes verified hop-by-hop and end-to-end, and the built-in `"e2e"` extension encrypts
application streams end-to-end with hybrid Secp256k1+ML-KEM-768 per stream, HKDF-SHA256 key
derivation, and ChaCha20-Poly1305 per frame to the recipient's delegatee session public key.

Circuit-level metadata privacy is provided by the dedicated privacy layer (`crates/node/src/onion`
and `crates/aez`)—guard-closed Sphinx/AEZ v5 loops over direct edges, dormant-by-default outbound
lanes (`OnionIdleFloor::OFF`, `#1314`) with active-window constant-rate slot pacing (substituting
real cells for cover, plus configurable background cover floors), pinned entry guards, paid
`SlotRoster` admission, fixed cell size classes, world-facing `tcp`/`https`/`udp` exits (powering
HTTP `CONNECT`, the selective IPv4/TCP TUN gateway, Onion WebView, and multi-hop Onion TURN), and
composable Kleisli `invoke` pipelines. See [Onion Routing & Kleisli Pipelines](../onion.md), the
[security model](https://github.com/RingsNetwork/rings/blob/master/SECURITY.md#layer-contracts),
and the [Rings whitepaper](https://rings.rs/papers/rings/).

#### Protocol and Identity Layer

Nodes address one another by 160-bit Decentralized Identifiers (DIDs) placed around the modular
ring `Z / 2^160 Z` (implementing `rings_algebra::AbelianGroup`, used for Chord clockwise distance
`(b - a) mod 2^160` and power-of-two finger offsets `(n + 2^k) mod 2^160`). Account identities
authorize short-lived post-quantum hybrid delegatee session keys (`DelegateeKey`, pairing
`Secp256k1MlDsa44` signing and `Secp256k1MlKem768` encapsulation) through signed `Delegation`
proofs over eight root schemes (`secp256k1`, `eip191`, `bip137`, `secp256r1`, `ed25519`,
`bls12-381`, `ml-dsa-44`, or `slh-dsa-sha2-128s`) without exposing the account's long-term private
key to the node. All pure cryptographic primitives live in `rings-crypto` over `rings-algebra`.

#### Application Extension Layer

Upper-layer protocols are registered on `Node` (projected to Browser WASM and C FFI via `Provider`)
as pure state machines (`Protocol::step`) paired with namespace-isolated effect interpreters
(`Interpret`). Inbound `AppMessage` frames are authenticated and replay-checked by `rings-core`,
routed directly to their registered namespace queue, stepped synchronously to produce `Effect`
values, and interpreted over a namespace-scoped `Scope` capability (overlay `send` and bounded
self-feedback) with no cross-namespace state access.

## Workspace Crate Map

The repository workspace contains 21 crates (19 published to crates.io plus 2 internal crates):

| Crate | Package | Role |
|---|---|---|
| `crates/aez` | `rings-aez` | AEZ v5 wide-block cipher for fixed-width onion cell layers |
| `crates/algebra` | `rings-algebra` | Algebraic structure traits (`AbelianGroup`, `Field`, `PartialJoinSemilattice`, `Category`, `NttDomain`, etc.) and law witnesses |
| `crates/cli` | `rings-cli` | Unified `rings` CLI binary composing `node`, `tun`, `dns`, `proxy`, `exit`, `tui`, and `turn` via Cargo feature flags (`full` enabled by default in releases) |
| `crates/codec` | `rings-codec` | Canonical Postcard wire codec with trailing-byte rejection |
| `crates/core` | `rings-core` | Chord DHT, CRDT storage, delegation protocol, replay/quotas, swarm |
| `crates/crypto` | `rings-crypto` | Pure classical (`ecc`), lattice (`ML-DSA-44`, NTT), hash-based (`SLH-DSA-SHA2-128s`), and hybrid (`Secp256k1MlKem768`, `Secp256k1MlDsa44`) crypto |
| `crates/derive` | `rings-derive` | Procedural macros (`#[wasm_export]`, `wasm` feature) |
| `crates/dns-relay` | `rings-dns-relay` | Authoritative `<did>.<zone>` DNS server + IPv6 TCP ingress relay |
| `crates/tun` | `rings-tun` | Selective IPv4/TCP TUN gateway (`smoltcp`) + `rings-tun-helper` helper |
| `crates/logo` | `rings-logo` | Internal SVG/PNG branding asset generator (`publish = false`) |
| `crates/measure` | `rings-measure` | Pure local aMule credit, reliability windows, provisional evidence store |
| `crates/network-policy` | `rings-network-policy` | Shared public-IP / public-host egress predicates (SSRF defense) |
| `crates/node` | `rings-node` | Canonical `Node` library, onion stack, mail, C FFI, Browser WASM `Provider` |
| `crates/rpc` | `rings-rpc` | JSON-RPC 2.0 `Method` catalog, authorization classes, DTOs, HTTP client |
| `crates/runtime` | `rings-runtime` | Native (`tokio`) and browser WASM async executor & timer contracts |
| `crates/test-support` | `rings-test-support` | Internal deterministic test utilities (`publish = false`) |
| `crates/transport` | `rings-transport` | Decoupled transport traits, N-step handshake, WebRTC, TURN-over-TCP/TLS bridge |
| `crates/tui` | `rings-tui` | Interactive 6-tab Ratatui terminal operator workbench (`rings-tui`) |
| `crates/turn` | `rings-turn` | Hybrid PQ KEM (`Secp256k1MlKem768`) and `StatelessTurnTicket` UDP/TCP RFC 5766 TURN server (`rings-turn`) |
| `crates/turn-service` | `rings-turn-service` | TURN DHT discovery (`turn_services`), `turn.ticket` invoke, multi-hop `onion::udp` bridge |
| `crates/webview` | `rings-webview` | Reusable Onion WebView gateway primitives & opaque-origin CSP sandbox policy |
