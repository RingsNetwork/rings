# rings-turn

Stateless RFC 5766 TURN server for Rings Network using hybrid post-quantum `Secp256k1MlKem768` control-plane ticket encapsulation and symmetric `ChaCha20-Poly1305` stateless session tickets (`StatelessTurnTicket`) instead of per-client password databases.

<!-- ANCHOR: model -->
## When to Use `rings-turn`

WebRTC peers normally establish direct UDP datachannels via STUN hole-punching (`typ host` / `typ srflx`), while pairwise non-transitive NAT gaps on the overlay are bridged automatically via multi-predecessors and passive 1-hop `TopoInfo` hints. Use `rings-turn` to establish direct WebRTC links across strict NATs/firewalls or enforce zero-database relay access control:

1. **Symmetric NAT & Carrier-Grade NAT (CGNAT)**:
   When both peers are behind Symmetric NATs (common on 4G/5G mobile networks, residential CGNAT, or strict cloud NAT gateways) where external UDP port mappings change per destination, STUN cannot punch a direct path and a TURN relay (`typ relay`) completes the WebRTC edge.
2. **Restricted-UDP & Completely UDP-Blocked Firewalls**:
   Environments that block arbitrary peer-to-peer UDP traffic, either permitting UDP only to infrastructure ports (`3478` and `--min-port` / `--max-port`) or blocking outbound UDP altogether, where `rings-turn`'s dual UDP+TCP listener paired with `rings-transport`'s `TurnTcpBridge` (`?transport=tcp` and `turns://`) establishes full WebRTC datachannels over TCP/TLS.
3. **Zero-Database Post-Quantum Control Plane + O(1) Symmetric STUN Plane**:
   Because RFC 5389 caps STUN `USERNAME` at `512` bytes while hybrid post-quantum KEM capsules (`1,121` B) and PQ signatures (`ML-DSA-44` `2,420` B, `SLH-DSA-SHA2-128s` `7,856` B) exceed a single STUN attribute, `rings-turn` performs `Secp256k1MlKem768` encapsulation and signature verification once in the control plane (`TurnTicketAuthority` / `turn.ticket` onion invoke) and seals a `90`-byte `ChaCha20-Poly1305` `StatelessTurnTicket` (`tkt-<base58>`, ~127 bytes). Every subsequent STUN/TURN packet verifies in O(1) symmetric AEAD time with zero public-key operations and zero per-client password storage.
4. **Private / Permissioned Overlay Relays**:
   Operators running private or consortium Rings overlays can pass `--allow-did <did1,did2,...>` (`RINGS_TURN_ALLOW_DIDS`) so only authorized DIDs (or session delegations issued by those DIDs) may acquire principal TURN tickets.

## How PQ Control-Plane + Stateless AEAD Ticket Authentication Works

Standard WebRTC clients (both browser `RTCPeerConnection` and native `webrtc-rs`) authenticate to TURN servers using the RFC 5389 / RFC 5766 long-term credential mechanism:

```text
  Client (Native / Browser)                                   rings-turn Authority (server_kem_sk, ticket_keyring)
  -------------------------                                   ----------------------------------------------------
  1. Control-plane ticket issuance (turn.ticket / TurnTicketMinter):
     - Encapsulate (kem_capsule, ss_turn) = Encap(server_kem_pk)
     - Optional client proof signing pack_turn_ticket_auth:
       DelegateeKey (Secp256k1MlDsa44) | Account (all 8 schemes)
     - Send TurnTicketControlRequest -----------------------> 2. Verify client proof & policy (if non-anonymous)
                                                                 Decapsulate ss_turn = Decap(server_kem_sk, kem_capsule)
                                                                 Sample session_id (16 B) & credential_seed (16 B)
                                                                 credential_secret = HKDF-SHA256(ss_turn, credential_seed)
                                                                 Seal 90 B ChaCha20-Poly1305 StatelessTurnTicket
                                     <----------------------- Return IssuedTurnTicket { ticket, session_id, credential_seed, expires_at_ms }
     - username   = "tkt-" || base58(ticket) (~127 B <= 512 B)
     - credential = base58(HKDF-SHA256(ss_turn, credential_seed))

  3. Send STUN/TURN Allocate Request -----------------------> 4. DelegationAuthHandler::authenticate(username, realm):
     - USERNAME = "tkt-<base58>"                                 - Open 90 B StatelessTurnTicket via TurnTicketKeyring (O(1) AEAD)
     - MESSAGE-INTEGRITY =                                       - Verify ticket expiry & TurnAdmissionPolicy (for Principal subjects)
         HMAC-SHA1(MD5(username : realm : credential), pkt)      - Recover credential_secret -> MD5(username : realm : credential)
                                                                 - Consume single-use reservation on Allocate when required
```

Three orthogonal `TurnTicketSubject` variants are supported inside `StatelessTurnTicket`:

- **`AnonymousReservation` (Single-Use, Unlinkable)**:
  - Acquired anonymously over an onion `invoke` loop (`turn.ticket` at `invoke<4096,1024,500ms>`), exposing **zero `Did` or `Delegation` bytes** to the TURN server or on the wire. Consumes a single reservation slot in `TurnAllocationCore` on `Allocate`.
- **`PrincipalReservation(Did)` (Single-Use, Admitted Principal)**:
  - Enforces `TurnAdmissionPolicy::is_admitted(did)` and consumes a single reservation slot on `Allocate`.
- **`PrincipalLease(Did)` (Multi-Allocation Session / Account Lease)**:
  - Issued from `DelegateeKey` (`Secp256k1MlDsa44`), any of the 8 root `Account` signature schemes (`Secp256k1`, `EIP191`, `BIP137`, `Ed25519`, `Secp256r1`, `Bls12381`, `MlDsa44`, `SlhDsaSha2_128s`), or operator `TurnTicketKeyring::mint_credentials`. Valid across WebRTC peer connections until `expires_at_ms`, and rotated in lockstep by `Processor::renew_delegatee_key`.

### Single-Hop Threat Model

| Party | Learns | Does NOT Learn |
| --- | --- | --- |
| TURN server (`AnonymousReservation`) | Client IP, remote peer IP (`XOR-PEER-ADDRESS`), relayed bytes (DTLS/SRTP ciphertext) | Client `Did`, client `Delegation`, client overlay address during `turn.ticket` issuance |
| TURN server (`PrincipalLease` / `PrincipalReservation`) | Client IP, remote peer IP, client `Did` | Root private key |
| Remote WebRTC peer (relay-only policy) | TURN server public relay address (`XOR-RELAYED-ADDRESS`) | Client IP (when ICE uses relay candidates only) |
| Passive UDP observer | Opaque AEAD-sealed STUN `USERNAME` (`tkt-…`, ~127 B) and packet sizes/timing | Client `Did`, `credential_secret` password, or `ss_turn` |
<!-- ANCHOR_END: model -->

## Cargo Features

| Feature | Default | Provides |
| --- | --- | --- |
| `credentials` | always compiled | Stateless AEAD tickets and PQ KEM credential types (`TurnCredentials`, `StatelessTurnTicket`, `TurnTicketKeyring`, `TurnTicketAuthority`, `TurnTicketMinter`, `PendingTurnKemClient`, `format_turn_server_url`, `extract_turn_server_kem_pubkey`). No `turn`/`stun`/`webrtc-util` server dependencies; builds for `wasm32`. This is the feature `rings-node` depends on. |
| `server` | yes | Native RFC 5766 TURN server runtime: `TurnServer`, `TurnServerConfig`, `DelegationAuthHandler`, and the transport-agnostic relay backend API (`TurnDatagramRelay`, `TurnDatagramRelayFactory`, `TurnAllocationCore`) used by `rings-turn-service`'s `onion::udp` bridge. Native targets only. |
| `cli` | yes | The standalone `rings-turn` binary (implies `server`). |

Credential-only consumers should depend on `rings-turn` with `default-features = false, features = ["credentials"]`.

## Standalone Binary (`rings-turn`)

`rings-turn` ships as a standalone CLI binary in `crates/turn/bin/rings-turn.rs`.

### Build & Install

```bash
# Build from the workspace
cargo build --release -p rings-turn --bin rings-turn

# Or install directly
cargo install --path crates/turn
```

### CLI Options & Environment Variables

```text
Usage: rings-turn [OPTIONS]

Options:
      --listen <LISTEN>
          UDP and TCP socket address to listen on for STUN/TURN requests
          [env: RINGS_TURN_LISTEN=] [default: 0.0.0.0:3478]
      --realm <REALM>
          TURN authentication realm advertised in 401/438 challenges
          [env: RINGS_TURN_REALM=] [default: rings]
      --public-ip <PUBLIC_IP>
          Public IPv4/IPv6 address advertised in XOR-RELAYED-ADDRESS.
          Defaults to the relay bind IP (or localhost of the relay bind IP's family when unspecified)
          [env: RINGS_TURN_PUBLIC_IP=]
      --advertised-ip <ADVERTISED_IP>
          Optional public IPv4/IPv6 address advertised for the TURN UDP listener URL.
          Defaults to --public-ip when its address family matches --listen, or the listener IP
          [env: RINGS_TURN_ADVERTISED_IP=]
      --relay-bind-ip <RELAY_BIND_IP>
          Local IPv4/IPv6 address bound when allocating relay UDP sockets.
          Defaults to the listener IP
          [env: RINGS_TURN_RELAY_BIND_IP=]
      --min-port <MIN_PORT>
          Inclusive lower bound for allocated relay UDP ports
          [env: RINGS_TURN_MIN_PORT=]
      --max-port <MAX_PORT>
          Inclusive upper bound for allocated relay UDP ports
          [env: RINGS_TURN_MAX_PORT=]
      --channel-bind-timeout-secs <CHANNEL_BIND_TIMEOUT_SECS>
          ChannelBind timeout in seconds (0 uses the RFC 5766 default of 600s)
          [env: RINGS_TURN_CHANNEL_BIND_TIMEOUT_SECS=] [default: 0]
      --server-kem-key <SERVER_KEM_KEY>
          Hex-encoded 96-byte Secp256k1MlKem768SecretKey seed for control-plane TURN KEM decapsulation.
          When omitted, a fresh key is generated on startup and its public key URL (?kem=...) is logged
          [env: RINGS_TURN_SERVER_KEM_KEY=]
      --ticket-key <TICKET_KEY>
          Hex-encoded 32-byte ChaCha20-Poly1305 symmetric key for sealing stateless TURN tickets.
          When omitted, a fresh key is generated on startup
          [env: RINGS_TURN_TICKET_KEY=]
      --allow-did <ALLOW_DIDS>
          Optional comma-separated allowlist of DIDs allowed to allocate TURN relays.
          When omitted, any cryptographically valid Rings signature is admitted
          [env: RINGS_TURN_ALLOW_DIDS=]
      --allow-private-peers
          Allow relay sockets to exchange UDP packets with loopback, link-local, or private
          peer addresses (disabled by default to prevent SSRF / local-network amplification)
          [env: RINGS_TURN_ALLOW_PRIVATE_PEERS=]
      --max-nonces <MAX_NONCES>
          Maximum number of active nonce challenges tracked concurrently
          [env: RINGS_TURN_MAX_NONCES=] [default: 4096]
      --max-allocations <MAX_ALLOCATIONS>
          Maximum number of active TURN relay allocations stored concurrently
          [env: RINGS_TURN_MAX_ALLOCATIONS=] [default: 1024]
      --max-reservations <MAX_RESERVATIONS>
          Maximum number of unclaimed session-ticket reservations stored concurrently (0 disables)
          [env: RINGS_TURN_MAX_RESERVATIONS=] [default: 256]
      --max-reservation-ttl-secs <MAX_RESERVATION_TTL_SECS>
          Maximum lifetime in seconds of an unclaimed session-ticket reservation
          [env: RINGS_TURN_MAX_RESERVATION_TTL_SECS=] [default: 60]
      --max-lease-ttl-secs <MAX_LEASE_TTL_SECS>
          Maximum PrincipalLease ticket lifetime in seconds (24h default; prevents unbounded
          Account-proof leases from pinning ticket keys)
          [env: RINGS_TURN_MAX_LEASE_TTL_SECS=] [default: 86400]
      --max-allocation-session-lifetime-secs <MAX_ALLOCATION_SESSION_LIFETIME_SECS>
          Maximum total session lifetime in seconds for a claimed reservation allocation (24h
          default; clamps cumulative Refresh extensions so ticket keys can always retire)
          [env: RINGS_TURN_MAX_ALLOCATION_SESSION_LIFETIME_SECS=] [default: 86400]
      --ticket-key-rotation-secs <TICKET_KEY_ROTATION_SECS>
          Optional interval in seconds at which the symmetric ticket key rotates automatically
          [env: RINGS_TURN_TICKET_KEY_ROTATION_SECS=]
      --max-permissions-per-allocation <MAX_PERMISSIONS_PER_ALLOCATION>
          Maximum number of active peer IP permissions per TURN allocation
          [env: RINGS_TURN_MAX_PERMISSIONS_PER_ALLOCATION=] [default: 64]
  -h, --help
          Print help
  -V, --version
          Print version
```

### Example Commands

1. **Public standalone TURN server on a cloud VM (with persistent `--ticket-key` and firewall port range `49152..=65535`)**:
   ```sh
   rings-turn \
     --listen 0.0.0.0:3478 \
     --public-ip 203.0.113.10 \
     --relay-bind-ip 0.0.0.0 \
     --min-port 49152 \
     --max-port 65535 \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
   ```
   Mint a ready-to-use `turn://tkt-...:<pass>@203.0.113.10:3478` lease credential directly with `rings-turn mint`:
   ```sh
   rings-turn mint \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
     --url turn://203.0.113.10:3478 \
     --did 0x1111111111111111111111111111111111111111 \
     --ttl-secs 86400
   ```

2. **Private TURN server restricted to specific DIDs**:
   ```sh
   rings-turn \
     --listen 0.0.0.0:3478 \
     --public-ip 203.0.113.10 \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
     --allow-did 0x1111111111111111111111111111111111111111,0x2222222222222222222222222222222222222222
   ```

### Ticket key rotation

`--ticket-key-rotation-secs` generates a new sealing key at each interval. Generated keys remain
available until their tickets expire and their pending requests, allocations, and cached deletion
responses release them. The ring holds at most 256 key IDs. When no ID is safely reusable,
automatic rotation logs a warning and defers; issuance continues with the current key.

Explicit operator keys (`--ticket-key` or `rotate_ticket_key`) stay pinned because independent
issuers can mint tickets with unobserved expiration times. Manual rotation rejects IDs still in
use. Long-lived tickets and allocations can delay rotation. Generated keys are in memory only
and are lost on restart, along with allocations.

## Configuring Rings Nodes to Use `rings-turn`

- **Anonymous overlay ticket mode (`rings-turn-service`)**: acquire `turn://tkt-…:<pass>@host:port` over `turn.ticket` (`rings-turn-service ticket` or `request_turn_ticket`) and pass the resulting pre-issued credential URL to `ice_servers`.
- **Pre-issued operator lease (`TurnCredentialMode::PreIssued`, default)**: mint `turn://tkt-…:<pass>@host:port` with `rings-turn mint`, `rings-turn-service sign`, or `TurnTicketKeyring::mint_credentials` and configure `ice_servers` directly; unexchanged `?kem=` templates fail closed until exchanged for a ticket.
- **Programmatic `TurnTicketMinter` (`TurnCredentialMode::Delegatee` / `TurnCredentialMode::Account`)**: pass `turn://...?kem=<base58check>` templates with an `Arc<dyn TurnTicketMinter>` so `Processor` exchanges `?kem=` for `StatelessTurnTicket` credentials and rotates them in lockstep whenever `DelegateeKey` is renewed in process.
- Explicit credentials (`turn://user:pass@other-turn.example.org:3478`) are preserved as-is for compatibility with third-party TURN servers.
