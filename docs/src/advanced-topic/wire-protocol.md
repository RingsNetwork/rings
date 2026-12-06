# Wire Protocol & LZ4 Compression

Rings frames every overlay message, link-control exchange, and chunked envelope behind a strict,
version-pinned binary wire contract implemented across `crates/codec` and
`crates/core/src/message/payload/`.

## Binary codec (`rings-codec`)

All structured wire types (`MessagePayload`, `LinkControl`, `Transaction`, `WireHandshake`,
registry descriptors, and storage payloads) encode with `rings-codec` (Postcard):

- Canonical serialization in compact variable-length binary form.
- Strict trailing-byte rejection on decode (`from_bytes` fails if any unconsumed byte remains).
- Compact binary `Did` (fixed 20 bytes) and secp256k1 `PublicKey` encodings rather than text hex or
  base58 strings inside wire frames.

## Frame header & version cutover (`WIRE_VERSION`)

Every frame transmitted over a Rings connection begins with an exact 9-byte header:

```text
frame        = MAGIC ‖ wire_version ‖ tag ‖ body
MAGIC        = "RINGS\0"          (6 bytes, fixed forever)
wire_version = u16 big-endian     (WIRE_VERSION = 8 in the current prerelease)
tag          = u8                 (0 = Payload, 1 = LinkControl, 2 = CompressedPayload,
                                   3 = Fragment, 4 = CreditSignal, 5 = RawCustom, 6 = Encrypted)
```

| `tag` byte | Variant | Meaning |
|---|---|---|
| `0` | `FrameKind::Payload` | Uncompressed postcard-encoded `WirePayload` (or self-contained `MessagePayload`) |
| `1` | `FrameKind::LinkControl` | Unsigned link-local control (`Known`, `Unknown`, `Ping`, `Pong`) |
| `2` | `FrameKind::CompressedPayload` | LZ4-compressed `WirePayload` (`DhtControl` / `Storage` only) |
| `3` | `FrameKind::Fragment` | Sub-signature link fragment (`Chunk` with `[u32; 2]` indices) reassembled prior to verification |
| `4` | `CreditSignal` | Transport-private per-lane credit/shrink/return signal |
| `5` | `RawCustom` | Standalone custom transport payload without a protocol header |
| `6` | `FrameKind::Encrypted` | Inner protocol frame protected by the hybrid link KEM session's ChaCha20-Poly1305 keys |

Canonical protocol frames (`tag` in `0..=3` or `6`) pass directly through `rings-transport` with zero
extra wrapper bytes and zero buffer copies.

### Link KEM handshake & explicit key confirmation (`ConnectLinkKem`)

Every multi-step connection handshake (`ConnectStep::InitialOffer` + `ConnectStep::FinalAnswer` or
step-1 `ConnectStep::Continuation`) establishes per-generation directional `ChaCha20-Poly1305` and
`HMAC-SHA256-128` hop-MAC keys using an ephemeral `Secp256k1MlKem768` hybrid KEM exchange:

- **Step 0 (`ConnectLinkKem::Offer`)**: carries the initiator's ephemeral `Secp256k1MlKem768PublicKey`
  (`1,217` bytes) and marks the connection attempt as keyed.
- **Step 1 (`ConnectLinkKem::Answer(LinkKemAnswer)`)**: carries the responder's
  `Secp256k1MlKem768Ciphertext` (`1,121` bytes) paired with a `32`-byte HKDF-SHA256 key-confirmation
  tag (`confirm_tag`, expanded with info `rings-core:link-key-confirm:r2i:v1`) derived from the
  hybrid KEM root secret bound to `(network_id, initiator_did, responder_did, offer_pk, ciphertext)`.
- **Explicit key confirmation**: before installing session keys or admitting the connection, the
  initiator decapsulates `ciphertext`, derives the expected `confirm_tag`, and verifies it in
  constant time. Any mismatch (including ML-KEM implicit rejection on an encapsulation to a wrong
  public key or corrupted ciphertext) aborts the handshake cleanly.
- **Fail-closed keyed links**: once an attempt is marked keyed, both the outbound send path and the
  inbound receive path reject missing session keys rather than falling back to plaintext frames.
  Unkeyed `ConnectStep::OneStepOffer` handshakes are restricted to test/dummy builds.

### Compact `WirePayload`, `PacketRoute`, & sub-signature fragmentation

`WirePayload` factors routing and forwarding-hop proofs into `PacketRoute`, and link fragmentation runs below signatures:

- **`PacketRoute`**:
  - `Direct`: 1-hop direct packet emitted by `origin` directly to `transaction.destination` (`next_hop == destination == transaction.destination`, `hop_budget == HopBudget::MAX`, `stage == RouteStage::TOWARD`, `path == None`, `forwarder == None`), encoded as a single tag byte (`0` carrier fields and `0` hop-signature bytes).
  - `OriginRouted(WireRelay)`: locally originated Hop 0 multi-hop or path-bearing packet (`forwarder == None`, non-default carrier), carrying `WireRelay` with `0` hop-signature bytes; decoding rejects `OriginRouted` when its carrier matches `Direct`.
  - `Forwarded { relay, forwarder }`: multi-hop relayed packet re-signed by a distinct intermediate hop (`forwarder.delegation != origin.delegation`) under `PAYLOAD_DOMAIN_TAG`; decoding and verification reject self-relay frames repeating the origin delegation.
- **`WireRelay`**: elides `destination` when it equals `transaction.destination` (`redirected_destination: None`, saving 20 bytes) and elides `next_hop` when it equals `relay.destination` (`intermediate_next_hop: None`, saving another 20 bytes on final-hop frames).
- **Sub-signature link fragmentation (`MAX_CHUNK_ENVELOPE_OVERHEAD = 55`)**: oversized payloads are signed once and streamed as `FrameKind::Fragment` link frames (`[u32; 2]` position/total + `ChunkMeta`), reassembled inline before signature verification with zero per-chunk signatures and only a `55`-byte worst-case per-fragment overhead.

### Version-cutover contract

- **Zero multi-version negotiation**: a node admits a frame or out-of-band handshake payload **only**
  when `wire_version == WIRE_VERSION` (`8`). The cutover does not provide old wire, session-key,
  or persistent-store compatibility; deploy all participants with fresh storage namespaces as
  described in [Upgrading](https://github.com/RingsNetwork/rings/blob/develop/UPGRADING.md).
- **Pre-versioning rejection**: legacy pre-versioning frames opening with `RINGS-PAYLOAD` or
  `RINGS-LINK` (which differ at byte 6: `'-'` instead of `'\0'`) are explicitly rejected before
  deserialization as `IncompatibleWireVersion { theirs: BeforeVersioning }` (JSON-RPC error `210`).
- **Golden-vector enforcement**: `test_wire_goldens` across `rings-core`, `rings-node`, and
  `rings-turn-service` pins exact SHA-256 hashes of serialized wire layouts so any unintentional
  change breaks CI immediately.

## Bounded LZ4 compression (`CompressedPayload`)

To cut DHT control and storage replication bandwidth without exposing secret or fixed-width
traffic to compression-oracle or length-leak risks:

1. **Strict category boundary (`permits_wire_compression`)**: ONLY `MessageCategory::DhtControl`
   and `MessageCategory::Storage` frames may emit `FrameKind::CompressedPayload`.
   `MessageCategory::Application` (including `AppMessage` session-keyed E2E streams and
   fixed-width Sphinx/AEZ onion cells) **never compresses on the wire**.
2. **Static protocol dictionary (`WIRE_COMPRESSION_DICT`)**: `lz4_flex::block::compress_with_dict`
   uses an in-crate compile-time dictionary (`<= 64 KiB`) seeded with WebRTC SDP/ICE attributes,
   delegation tags, and URI boilerplate. Compression is emitted **only** when the compressed body
   is strictly smaller than the uncompressed body; otherwise the frame uses `FrameKind::Payload`.
3. **Decompression-bomb defense (`MAX_COMPRESSED_PAYLOAD_BYTES`)**: both compression and
   decompression enforce an explicit ceiling equal to `MAX_CHANNEL_MESSAGE_SIZE` (`64 KiB` /
   `65,536` bytes) for the uncompressed `WirePayload`, allocating at most that ceiling before
   reading untrusted LZ4 tokens and charging inbound memory and reassembly quotas against the
   **uncompressed** frame length (`from_wire_with_uncompressed_len`).

## Large-message chunking

Logical messages larger than a connection's negotiated `max_message_size` (up to
`TRANSPORT_MAX_SIZE = 60_000_000` bytes / 60 MB) are segmented into `FrameKind::Fragment` link
frames, reassembled prior to signature verification by bounded `ReassemblyLimits` (`production` or
`constrained` profile), and charged to inbound lane credit and origin quotas once per reassembled
message.

## Related chapters

- [Delegation References on a Link](delegation-references.md) — inline vs 20-byte digest references inside `WirePayload`
- [Transaction Replay Protection](transaction-replay.md) — signing domains and per-class replay windows
- [API](../jsonrpc.md#wire-version) — inspecting `wire_version` via `nodeDid` and error `210`
