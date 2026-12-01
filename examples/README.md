# Examples

This directory contains runnable examples and integration tests for the example
surfaces.

## Test Commands

Run the workspace examples that are Cargo workspace members:

```bash
cargo test -p rings-mailbox-example
cargo test -p rings-native-example
cargo test -p rings-relay-example
```

`rings-mailbox-example` is the DNS relay's mailbox, `me@<did>.<zone>`: SMTP in, IMAP out,
tested behind the relay's DNS and ingress; it also receives at `<did>@<domain>` through mail
gateways, and holds the mail gateway, tested over a stand-in DHT. `rings-native-example` includes the example extension protocol and a session-keyed
ECIES E2E stream round trip. `rings-relay-example` includes deterministic
local TCP/UDP echo tests in addition to overlay relay tests.

The browser node console, landing & article site (`rings.rs`), Onion WebView, and Chrome MV3
extension live in the standalone
[`RingsNetwork/rings-frontend`](https://github.com/RingsNetwork/rings-frontend) repository.

Run the standalone dweb wasm/Yew demo from its own workspace:

```bash
cd examples/dweb && wasm-pack test --headless --chrome
```

Run the FFI Python integration tests after building the cdylib:

```bash
cargo build -p rings-node --features ffi
python -m pip install web3 cffi pytest
RINGS_FFI_REQUIRE_LIBRARY=1 pytest examples/ffi/tests
```

`crates/node/include/rings.h` is the crate-owned FFI header consumed by the
Python, Swift, and Kotlin/JNA examples. The Python tests create two FFI providers
and connect them with the raw offer/answer/accept RPC path. The desktop Swift and
Kotlin smoke tests retain two distinct signer callbacks and verify response/free
and provider-destroy ownership against the same deterministic C fixture. See the
[desktop FFI guide](ffi/README.md) for their build and test commands.
