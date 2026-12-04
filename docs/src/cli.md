# Operate a Node from the CLI

`rings` is one binary in two roles. `rings run` is the node: it joins the overlay and serves the
JSON-RPC API. Every other subcommand is a client of a running node: it reads the same
`config.yaml` to find the node's endpoint and the Bearer token that guards its internal API,
issues one request, and prints the reply. The [API chapter](jsonrpc.md) documents the methods
the clients call; this chapter documents the commands.

```text
rings [--log-level <LEVEL>] [--runtime <FLAVOR>] <command> [options]

  init          Initializes a node with the given configuration.
  new-delegation   Creates a new delegatee signing key.
  run           Runs a foreground, composable Rings node.
  connect       Connects to a remote peer.
  peer          Manages peers on the network.
  send          Sends a message to another peer.
  service       Registers or looks up a service on the network.
  registry      Reads raw normalized elements of a DHT registry topic.
  onion         Inspects onion exit descriptors or invokes 1-stage Kleisli onion loops.
  pubsub        Provides chat room-like functionality on the Rings Network.
  inspect       Show information of swarm: transport table, successors, predecessor, finger table.
```

Top-level options accepted before `<command>`: `--log-level <debug|info|warn|error|trace>`
(`LOG_LEVEL`, default `error`) and `--runtime <multi-thread|current-thread>` (`RUNTIME`,
default `multi-thread`).

`rings <command> --help` lists every option of a command; `rings run --help` is reproduced in
[Host a Native Node](host-a-native-node.md). For an interactive terminal workbench over the
same API, see [Interactive Terminal UI (`rings-tui`)](tui.md).

## Addressing the node

The client commands share these options:

| Option | Meaning | Default | Environment variable |
|---|---|---|---|
| `-c, --config <FILE>` | The node configuration to read | `~/.rings/config.yaml` | `CONFIG` |
| `-u, --endpoint-url <URL>` | The node's internal JSON-RPC endpoint | `endpoint_url` from the config, `http://127.0.0.1:50000` | `ENDPOINT_URL` |
| `--api-token-path <FILE>` | Bearer token file of the node's internal API; a relative path resolves next to the config file | `api_token_path` from the config | `API_TOKEN_PATH` |

Additional options use explicit `env` bindings shown in `--help` (for instance
`--remote-api-token-file` reads `RINGS_REMOTE_API_TOKEN_FILE`, while `--internal-api-port` on
`rings run` has no environment variable binding).

## Join the overlay

A node needs one peer to start from; Chord stabilization discovers the rest. There are four
ways to get that first connection.

### Through a peer's HTTP endpoint

```bash
rings connect node https://node.rings.rs
```

The remote peer's external API answers the handshake (`nodeDid`, `answerOffer`, `acceptAnswer`)
without authentication, so no token is needed by default. A peer that gates its handshake behind
its token takes `--remote-api-token-file <FILE>` (env `RINGS_REMOTE_API_TOKEN_FILE`). By default
the running node dials remote HTTP(S) endpoints directly and ignores ambient `HTTP_PROXY` and `HTTPS_PROXY` variables; to route remote
handshake RPC through an explicit HTTP(S) proxy, start `rings run` with
`--remote-rpc-proxy-url <URL>` (or set `remote_rpc_proxy_url` in
[config.yaml](advanced-topic/config.yaml.md#control-api)). Local CLI-to-node RPC always bypasses
proxies.

### Through a seed

```bash
rings connect seed file:///etc/rings/seed.json
rings connect seed https://example.org/seed.json
```

A seed is a JSON document listing peers by DID and endpoint URL; the node tries them in order:

```json
{
  "peers": [
    { "did": "0x…", "url": "https://node.rings.rs" }
  ]
}
```

An entry may carry an `api_token` for a peer whose handshake is gated.

### Through the DHT

```bash
rings connect did 0x…
```

Routes a connection request to the DID through the peers already connected; the two nodes then
exchange SDP over the overlay and open a direct datachannel.

### By hand

When neither node has a reachable HTTP endpoint, carry the handshake yourself. On the
initiator:

```bash
rings connect offer <peer-did>
```

prints an encoded offer. Deliver it to the peer, which answers it:

```bash
rings connect answer <offer>      # or `-` to read the offer from stdin
```

and prints an encoded answer (plus a status line on `stderr`). Bring that back to the initiator:

```bash
rings connect accept <answer>     # or `-`
```

If both sides hold a pending offer to each other and the answering node's offer prevails on the DID
tie-break, `rings connect answer` prints a counter-offer instead and notes this on `stderr`. In that
case, pass the counter-offer back to the peer for `rings connect answer <counter-offer>`, then
complete on the counter-offering node with `rings connect accept <answer>`.

[Exchange SDP](advanced-topic/exchange-sdp.md) explains what each message carries.

### Keeping a bootstrap peer reachable

Each `rings connect` form performs an immediate one-shot dial. To keep persistent connectivity
and heal automatically if all active links drop, configure target endpoints under
`bootstrap.peers` in [config.yaml](advanced-topic/config.yaml.md#bootstrap) (`BootstrapSupervisor`),
or pass `rings run` a seed document:

```bash
rings run --bootstrap-seed file:///etc/rings/seed.json
```

A `file://` seed document loads offline at startup, while an `http(s)://` seed document validates
reachability upfront before starting the daemon.

`rings run` then supervises those targets: whenever one is no longer reachable through the
overlay it is redialed through its HTTP endpoint, in a short burst first and then every five
minutes plus up to thirty seconds of jitter, until it is admitted again. A target that other
peers can route to is left alone.

## Peers

```bash
rings peer list
rings peer disconnect <address>
```

## Messages

```bash
rings send message <to-did> <namespace> <data>
```

Delivers `data` to the protocol the peer registered under `namespace`. Receiving applications
embed `rings-node` (in Rust, Browser WASM, or C FFI) and install a namespace-isolated extension
protocol.

```bash
rings pubsub <topic>
```

Opens a chat-room loop on `topic`: each line you type is published to the topic, and messages
other peers publish to it are printed as they arrive. Each message expires by the element
lifetime rule of [DHT storage](advanced-topic/chord.md#data-topic-storage).

## Services

```bash
rings service register <name>
rings service lookup <name>
```

`register` performs a low-level 10-minute topic write advertising this node as a provider of
`name` in the DHT (`lookup` returns the listed DIDs); production daemons automate continuous,
zero-tombstone lease renewal via the declarative `services:` section in `config.yaml` or
`NodeBuilder::register_task`. [Decentralized services](features/decentralized-services.md)
describes the model.

## Registries and onion circuits

```bash
rings registry lookup <topic> [--json]
rings onion exits [--service <tcp|https|udp>] [--include-expired] [--json]
rings onion invoke --shape <SHAPE> --backend <BACKEND> [--input-base64 <B64>] [--constants-base64 <B64>] [--did <DID>...] [--timeout-ms <MS>] [--json]
```

`registry lookup` reads the raw normalized elements and CRDT dot timestamps of any DHT registry
topic (such as `online_nodes`, `onion_exits`, `onion_invokes`, or external service topics like
`turn_services`). `onion exits` lists verified onion-exit descriptors, optionally filtered by
`tcp`, `https`, or `udp`. `onion invoke` evaluates a 1-stage Kleisli `invoke<In,Out,L>` loop over
a guard-closed Sphinx circuit, printing the base64 output frame on `stdout` (with the selected
stage DID and process epoch on `stderr`) or the full response object under `--json`.

For higher-level TURN discovery, anonymous `turn.ticket` acquisition, and operator `StatelessTurnTicket`
lease minting, use the companion [`rings-turn-service` CLI](turn-server.md#client-discovery--ticket-acquisition)
(`rings-turn-service lookup`, `rings-turn-service ticket`, `rings-turn-service sign`) or `rings-turn mint`.

## Inspect

```bash
rings inspect
```

Prints the swarm as the node sees it: the transport table, successors, predecessor, and finger
table.

## Delegations and keys

`rings init` writes the configuration and a bounded-authority delegatee signing key
(`~/.rings/delegatee_key` unless `-s, --delegatee-key` specifies another path), valid for 30 days by
default (`--ttl`). `rings new-delegation` mints a fresh delegatee key whenever you rotate
sessions. Those two delegation-creation commands accept `-k` or `--key-file` for the root account
signer, while `rings run` and the RPC client commands operate solely with the delegated session key
(`0600` on Unix). This deliberate key-hygiene separation lets you keep root or asset-holding account
keys completely off the daemon host.

Every frame a node sends carries its own delegation, and from 25 s before the delegation expires
(the signing horizon `h = e - 25 s`, one delivery bound keeping a frame from expiring in flight)
every outbound frame is refused. At startup `rings run` refuses any delegatee key already at
or past `h` (`DelegationHorizonReached`, error code `1003`) or whose private scalar does not match
the authorized delegatee DID. The horizon is checked at least once every 60 s against the wall
clock, so a host suspended across it still reacts within a minute of resuming.

Operators choose between two rotation modes:

1. **Online in-process renewal (`delegator_key` configured in `config.yaml`).** Set `delegator_key`
   to an owner-only (`0600`) ECDSA secret key file whose DID matches the node's DID (relative paths
   resolve next to `config.yaml`). At `max(h - 24 h, c + floor((h - c) / 2))` (24 hours before `h`
   for standard multi-day TTLs, or at the half-life for short TTLs), `rings run` reads
   `delegator_key`, mints a fresh `DelegateeKey` with the current delegation's `ttl_ms`, writes it
   atomically (`0600` sibling temporary file + `fsync` + `rename`) to `delegatee_key`, swaps it
   into the live node without restarting, retains the displaced key in memory until its expiry `e`
   so sealed mail and onion hops still open while peers learn the new descriptor, and immediately
   republishes its descriptors. If reading, minting, or persisting fails, the node logs a warning,
   increments `session_key.rotation_failed_total`, keeps the active key, and falls back to exiting
   at `h`.
2. **Offline issuance (no `delegator_key` on the daemon host).** Leave `delegator_key` unset so the
   account private key never resides on the node. `rings run` logs a one-time warning once `h` is
   within 24 hours and exits non-zero at `h` (`DelegationHorizonReached`). Before `h` (or in a
   pre-start hook before the supervisor restarts the daemon), mint and install a fresh
   `delegatee_key` with `rings new-delegation --key-file <FILE> --delegatee-key <PATH>` and restart
   `rings run`. A plain `Restart=always` supervisor without either `delegator_key` or a fresh
   `delegatee_key` cannot renew an expired key on its own and will fail fast at startup with
   `DelegationHorizonReached`.
