# TURN Server (`rings-turn`)

`rings-turn` is a standalone, stateless RFC 5766 TURN server for Rings Network that authenticates WebRTC relay allocations using Rings cryptographic signatures (**"signature as password"**) instead of a username/password database or shared HMAC secret.

{{#include ../../crates/turn/README.md:model}}

## Running `rings-turn`

Official GitHub Release builds of `rings` (`rings-cli`, default `full` features) include both the
standalone TURN server and the overlay TURN service/client commands under `rings turn`:

```bash
# Standalone RFC 5766 TURN server
rings turn server --listen 0.0.0.0:3478 --public-ip 203.0.113.10

# Overlay TURN service daemon, DHT discovery, anonymous onion ticket acquisition, and lease signing
rings turn init --public-ip 203.0.113.10
rings turn run -c rings-turn-service.yaml
rings turn lookup -c ~/.rings/config.yaml
rings turn ticket -c ~/.rings/config.yaml --json
rings turn sign --ticket-key <64-hex> --did 0x... "turn://203.0.113.10:3478?kem=<base58>" --json
```

You can also build or install the standalone `rings-turn` binary directly from the workspace:

```bash
cargo build --release -p rings-turn --bin rings-turn
# or
cargo install --path crates/turn
```

### Command-line interface

```text
Usage: rings-turn [OPTIONS]

Options:
      --listen <LISTEN>
          UDP and TCP socket address to listen on for STUN/TURN requests (binds both UDP and TCP; up to 512 TCP connections)
          [env: RINGS_TURN_LISTEN=] [default: 0.0.0.0:3478]
      --realm <REALM>
          TURN authentication realm advertised in 401/438 challenges
          [env: RINGS_TURN_REALM=] [default: rings]
      --server-kem-key <SERVER_KEM_KEY>
          Hex-encoded 96-byte Secp256k1MlKem768SecretKey seed for control-plane TURN KEM decapsulation.
          When omitted, a fresh key is generated on startup and its public key URL (?kem=...) is logged
          [env: RINGS_TURN_SERVER_KEM_KEY=]
      --ticket-key <TICKET_KEY>
          Hex-encoded 32-byte ChaCha20-Poly1305 symmetric key for sealing stateless TURN tickets.
          When omitted, a fresh key is generated on startup
          [env: RINGS_TURN_TICKET_KEY=]
      --public-ip <PUBLIC_IP>
          Public IPv4/IPv6 address advertised in XOR-RELAYED-ADDRESS.
          Defaults to --relay-bind-ip (or localhost of --relay-bind-ip's address family when unspecified)
          [env: RINGS_TURN_PUBLIC_IP=]
      --advertised-ip <ADVERTISED_IP>
          Optional public IPv4/IPv6 address advertised for the TURN listener URL.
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
      --max-permissions-per-allocation <MAX_PERMISSIONS_PER_ALLOCATION>
          Maximum number of active peer IP permissions per TURN allocation
          [env: RINGS_TURN_MAX_PERMISSIONS_PER_ALLOCATION=] [default: 64]
      --channel-bind-timeout-secs <CHANNEL_BIND_TIMEOUT_SECS>
          ChannelBind timeout in seconds (0 uses the RFC 5766 default of 600s)
          [env: RINGS_TURN_CHANNEL_BIND_TIMEOUT_SECS=] [default: 0]
      --allow-did <ALLOW_DIDS>
          Optional comma-separated allowlist of DIDs allowed to allocate TURN relays.
          When omitted, any cryptographically valid Rings signature is admitted
          [env: RINGS_TURN_ALLOW_DIDS=]
  -h, --help
          Print help
  -V, --version
          Print version
```

### Deployment examples

1. **Public standalone relay with bounded UDP port range** (open UDP **and TCP** `3478` plus relay UDP `49152-65535` in your firewall, and mint client lease URLs via `rings-turn mint`):

   ```bash
   rings-turn \
     --listen 0.0.0.0:3478 \
     --public-ip 203.0.113.10 \
     --relay-bind-ip 0.0.0.0 \
     --min-port 49152 \
     --max-port 65535 \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef

   rings-turn mint \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
     --url turn://203.0.113.10:3478 \
     --did 0x1111111111111111111111111111111111111111 \
     --ttl-secs 86400
   ```

2. **Private relay restricted to an allowlist of DIDs**:

   ```bash
   rings-turn \
     --listen 0.0.0.0:3478 \
     --public-ip 203.0.113.10 \
     --ticket-key 0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \
     --allow-did 0x1111111111111111111111111111111111111111,0x2222222222222222222222222222222222222222
   ```

### Ticket key rotation

`--ticket-key-rotation-secs` periodically generates a new sealing key. Earlier generated keys
remain available until every ticket they issued has expired and every pending request,
established allocation, and cached deletion response has released its key lease. Expiry alone
does not revoke an established allocation.

The one-byte ticket key ID limits the ring to 256 keys. If all IDs are still needed, automatic
rotation logs a warning and defers until a later interval; it keeps issuing with the current
key. Long-lived tickets and allocations can therefore delay rotation. Explicit operator keys,
including `--ticket-key` and keys installed through `rotate_ticket_key`, stay pinned because
independent issuers may mint tickets whose expiration the server cannot observe. Manual
rotation returns an error if the requested ID is still in use.

Generated keys are held in memory. Restarting the server discards those keys and allocations;
automatic rotation does not provide persistent ticket validity across restarts.

## TURN over TCP (`?transport=tcp`) and `turns://`

`rings-turn` automatically binds **both UDP and TCP** listeners on `--listen` (capped at `512`
concurrent TCP client connections using RFC 5766 / RFC 6062 STUN/ChannelData framing).

- **TCP traversal (`?transport=tcp`)**: on UDP-blocked or strict corporate/mobile networks,
  configure `ice_servers` with `turn://tkt-…:<pass>@203.0.113.10:3478?transport=tcp` (or exchange
  `turn://203.0.113.10:3478?transport=tcp&kem=<server_kem_pubkey>` via `TurnTicketMinter`).
  On native hosts, `rings-transport`'s built-in TURN-over-TCP/TLS bridge (`turn_tcp`) opens the TCP/TLS control and
  ChannelData link to the TURN server even when local OS UDP egress is blocked.
- **TLS termination (`turns://`)**: `rings-turn` does not terminate TLS inside the server binary.
  To serve `turns://turn.example.org:5349?kem=<server_kem_pubkey>`, place a TLS terminator (such
  as Caddy, Nginx stream, or HAProxy) on TCP port `5349` forwarding plaintext TCP to `rings-turn`'s
  `--listen` port.

## Configuring nodes to use `rings-turn`

- **Anonymous overlay ticket mode (`rings-turn-service`)**: acquire `turn://tkt-…:<pass>@host:port` over `turn.ticket` (`rings-turn-service ticket` or `request_turn_ticket`) and pass the resulting credential URL to `ice_servers`.
- **Pre-issued operator lease (`TurnCredentialMode::PreIssued`, default)**: mint `turn://tkt-…:<pass>@host:port` with `rings-turn-service sign` (or `TurnTicketKeyring::mint_credentials`) and configure `ice_servers` directly; unexchanged `?kem=` templates fail closed until exchanged for a ticket.
- **Programmatic `TurnTicketMinter` (`TurnCredentialMode::Delegatee` / `TurnCredentialMode::Account`)**: pass `turn://...?kem=<base58check>` templates with an `Arc<dyn TurnTicketMinter>` so `Processor` exchanges `?kem=` for `StatelessTurnTicket` credentials and rotates them in lockstep whenever `DelegateeKey` is renewed in process.
- When multiple TURN servers are configured for high availability, native WebRTC selects at most one TURN server per `RTCPeerConnection` in round-robin order (`#1316`), preventing redundant multi-server relay allocations.
- Explicit `turn://user:pass@host:port` entries are left untouched for third-party TURN servers.

## DHT Service Discovery and Anonymous `turn.ticket` Issuance (`rings-turn-service`)

Neither `rings-core` nor `rings-node` embeds TURN or WebRTC service primitives. Instead, the external `rings-turn-service` crate (`rings-turn-service`) runs a full foreground Rings node daemon (persistent `NodeStores` including authoritative replay storage, `BootstrapSupervisor`, HTTP JSON-RPC endpoints, and delegation horizon renewal) via `rings_node::native::daemon::run_foreground_node`, composing `rings-turn` over `rings-node`'s generic DHT lease registry and Sphinx `invoke` pipeline. It publishes a signed `TurnServiceDescriptor` (`(did, delegatee_public_key, process_epoch, server_kem_pubkey, turn_url)`) onto the `turn_services` DHT topic and issues unlinkable `StatelessTurnTicket` credentials over the `turn.ticket` onion `invoke` backend (`invoke<4096,1024,500ms>`), holding zero OS relay sockets until the client authenticates `Allocate`.

### Install and generate configuration

```sh
cargo +1.97.0 install --locked rings-turn-service
rings-turn-service init --output rings-turn-service.yaml --public-ip 203.0.113.10
rings-turn-service run --config rings-turn-service.yaml
```

`rings-turn-service init` generates a complete `TurnServiceDaemonConfig` YAML containing both a
full `node:` section (`rings_node::native::config::Config`, with `advertise_onion_relay: true`)
and a `turn_service:` section (plus an owner-only `api-token` next to the file). Note that
`node:` requires the same mandatory keys as `config.yaml` (`network_id`, `delegatee_key`,
`internal_api_port`, `external_api_addr`, `endpoint_url`, `stabilize_interval`, `data_storage`,
`measure_storage`), and `issue_tickets: true` requires `node.advertise_onion_relay: true`:

```yaml
node:
  network_id: 1
  delegatee_key: ~/.rings/delegatee_key
  internal_api_port: 50000
  external_api_addr: 127.0.0.1:50001
  endpoint_url: http://127.0.0.1:50000
  stabilize_interval: 15
  advertise_onion_relay: true
  data_storage:
    path: ~/.rings/data
    capacity: 200000000
  measure_storage:
    path: ~/.rings/measure
    capacity: 200000000
turn_service:
  listen_addr: 0.0.0.0:3478
  public_ip: 203.0.113.10
  advertised_ip: 203.0.113.10
  turn_url: turn://turn.example.org:3478
  relay_bind_ip: 0.0.0.0
  min_port: 49152
  max_port: 65535
  realm: rings
  allow_private_peers: false
  max_nonces: 4096
  max_allocations: 1024
  max_reservations: 256
  max_reservation_ttl_secs: 60
  max_permissions_per_allocation: 64
  channel_bind_timeout_secs: 0
  heartbeat_interval_secs: 30
  ttl_secs: 90
  issue_tickets: true
  ticket_invoke_policy:
    max_concurrent: 16
    max_invocations_per_minute: 120
  multi_hop_onion_udp: false
```

`turn_service.allow_dids` is optional and defaults to omitted (`None`), which admits any valid live
delegation or account signature (`AllowAnyDelegation`). Explicitly setting `allow_dids: []`
configures **ticket-only mode** (rejecting principal delegations/account credentials while still
admitting server-issued `turn.ticket` `AnonymousReservation` `StatelessTurnTicket` credentials), whereas setting
`allow_dids: ["0x..."]` restricts principal tickets to the listed delegator DIDs while still
admitting server-issued anonymous reservation tickets.

`rings-turn-service run` also accepts `--storage-path`, `--storage-capacity`, `--bootstrap-seed`,
`--api-token-path`, `--api-allowed-origin`, and `--allow-remote-external-api`.

### Client discovery & ticket acquisition

Any client node can discover live `TurnServiceDescriptor` entries from `turn_services`, encapsulate a `1,121`-byte `Secp256k1MlKem768` capsule to `server_kem_pubkey`, send `(kem_capsule, ttl_ms)` through a guard-closed Sphinx `invoke` loop matched to the exact `(did, process_epoch, delegatee_public_key)` stage, verify the returned `IssuedTurnTicket` against the descriptor's `server_kem_pubkey`, and receive a ready `turn://tkt-…:<pass>@host:port` ICE URL:

- **CLI (`rings-turn-service`)**, works out of the box against any running `rings run` or `rings-turn-service run` node (accepting either `~/.rings/config.yaml` or `rings-turn-service.yaml` via `-c`):
  ```sh
  # 1. Discover live advertised TURN services (or pass --ice-servers / --json)
  rings-turn-service lookup -c ~/.rings/config.yaml
  rings-turn-service lookup -c ~/.rings/config.yaml --ice-servers

  # 2. Acquire an anonymous single-use TURN ticket over a 5-hop Sphinx invoke loop
  #    (--json includes a decomposed W3C WebRTC `ice_server` { urls, username, credential } object)
  rings-turn-service ticket -c ~/.rings/config.yaml --ttl-secs 60
  rings-turn-service ticket -c ~/.rings/config.yaml --json

  # 3. Operator helper: mint stateless AEAD lease credentials from ticket_key for external WebRTC stacks
  rings-turn-service sign -c rings-turn-service.yaml --ticket-key <64-hex-chars> "turn://turn.example.org:3478?kem=<base58>" --json
  ```
- **Native Rust**: call `rings_turn_service::request_turn_ticket` in-process, `rings_turn_service::lookup_turn_services_via_rpc` / `rings_turn_service::request_turn_ticket_via_rpc` over `rings_rpc::jsonrpc::Client`, or install `"lookupTurnServices"` and `"requestTurnTicket"` local RPC handlers via `install_turn_client_rpc(provider)` (installed automatically by `rings-turn-service run` on its authenticated internal HTTP API).
- **C FFI / Browser WASM (`rings-node`)**: call local RPC [`lookupRegistry`](jsonrpc.md#provider-local-rpc-methods) with `{"topic": "turn_services"}` followed by [`onionInvoke`](jsonrpc.md#provider-local-rpc-methods) on backend `"turn.ticket"` at shape `"invoke<4096,1024,500ms>"`.
- **Browser WASM (`rings-turn-service --features browser`)**: call the exported `lookupTurnServices` and `requestTurnTicket` helpers directly.

### Single-hop vs. multi-hop Onion TURN

- **Single-hop private TURN (`multi_hop_onion_udp: false`, default)**: low-latency zero-DID profile. The TURN server binds a local UDP socket for each allocation and observes the client's IP and remote peer's IP when relaying media, **while never learning the client's `Did` or overlay identity**.
- **Multi-hop split-trust TURN (`multi_hop_onion_udp: true`)**: Tor-grade endpoint-separation profile. `rings-turn-service` attaches `OnionUdpRelayFactory` to `TurnServer`, bridging each `Allocate` across a dedicated 5-hop guard-closed [`onion::udp`](onion.md#world-facing-exits) session to a native exit node offering `udp` (`advertise_onion_exit: true`):
  - `XOR-RELAYED-ADDRESS` returned to the unmodified WebRTC/TURN client is the exit's bound UDP socket (`E_exit`).
  - `CreatePermission` and `ChannelBind` enqueue stateful peer-IP pinholes (`OnionUdpPinholeTable`) onto the ordered `onion::udp` stream ahead of subsequent outbound datagrams, dropping unpermitted inbound peer traffic at the exit before consuming return SURBs.
  - Intermediate `relay` hops observe only fixed-width AEZ-sealed Sphinx cells, while the exit observes `(E_exit, IP_peer)` without learning `IP_client` or `Did` (and the entry TURN node sees `IP_client` and `tkt-…` without emitting direct packets to `IP_peer` or learning `Did`).
  - **Profile trade-offs**: socket opens quantize to `250 ms` windows, active bursts pace through `send_outbox` slots across 6 overlay hops per round trip (with zero idle cover overhead when inactive under `OnionIdleFloor::OFF`, `#1314`), and datagrams multiplex over an ordered reliable `OnionSession` stream. Choose `false` for minimum interactive media latency, or `true` (sizing ICE/DTLS timeouts accordingly) when full entry/exit IP separation is desired.
