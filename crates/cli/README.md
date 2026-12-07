# rings-cli

Unified command-line interface (`rings`) for Rings Network.

## Feature Flags

`rings-cli` composes independent workspace crates through Cargo feature flags so release builds ship the full toolset while minimal builds can include only what is needed:

- `full` (default): enables `node`, `tui`, and `turn`
- `node`: Rings P2P node daemon and JSON-RPC client commands (`rings run`, `rings init`, `rings connect`, `rings peer`, `rings send`, `rings onion`, `rings registry`, etc.)
- `tui`: interactive terminal UI (`rings tui`)
- `turn`: standalone RFC 5766 TURN server and overlay TURN service / ticket client (`rings turn server`, `rings turn mint`, `rings turn init`, `rings turn run`, `rings turn lookup`, `rings turn ticket`, `rings turn sign`)

## Building

```sh
# Full release binary (default)
cargo build --release -p rings-cli --bin rings

# Minimal node-only binary
cargo build --release -p rings-cli --bin rings --no-default-features --features node
```
