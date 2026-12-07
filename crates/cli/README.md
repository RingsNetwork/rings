# rings-cli

Unified command-line interface (`rings`) for Rings Network.

## Feature Flags

`rings-cli` composes orthogonal workspace capabilities through Cargo feature flags so release builds ship the full toolset while minimal builds can include only what is needed:

- `full` (default): enables `node`, `tun`, `dns`, `proxy`, `exit`, `tui`, and `turn`
- `node`: core Rings P2P node daemon and JSON-RPC client commands (DHT, WebRTC, E2E/Mail, protocol-agnostic Onion engine; zero `rings-tun`, `rings-dns-relay`, `rings-tui`, or `rings-turn-service` dependencies)
- `tun`: native L3 TUN interface ingress (`rings-tun`, `rings run --tun` / `--gateway`)
- `dns`: local authoritative `<did>.<zone>` DNS relay ingress (`rings-dns-relay`)
- `proxy`: local HTTP CONNECT proxy ingress into Onion exits (`--onion-http-proxy-addr`)
- `exit`: public internet Onion exit worlds (`tcp`, `udp`, `https`)
- `tui`: interactive terminal UI (`rings tui`)
- `turn`: enables both `turn-server` and `turn-service`
- `turn-server`: standalone RFC 5766 TURN server (`rings turn server`, plus `rings turn mint` when `turn-service` is not enabled; zero `rings-node` dependency)
- `turn-service`: overlay TURN service daemon, DHT discovery, and anonymous Sphinx `turn.ticket` client (`rings turn init`, `rings turn run`, `rings turn lookup`, `rings turn ticket`, `rings turn sign`)

## Building

```sh
# Full release binary (default)
cargo build --release -p rings-cli --bin rings

# Minimal core P2P node binary (no tun/dns/proxy/exit/tui/turn)
cargo build --release -p rings-cli --bin rings --no-default-features --features node

# Public Onion exit relay node
cargo build --release -p rings-cli --bin rings --no-default-features --features node,exit
```
