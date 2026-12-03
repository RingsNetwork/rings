# Start Here

<img class="rings-mark" src="assets/rings.svg" alt="" width="56" height="56">

**Rings is a peer-to-peer network for the sovereign age.** Browser tabs and native daemons join
a unified Chord DHT overlay, address each other by DIDs, and communicate over direct WebRTC
datachannels with no application server in the data path. Initial links establish via 1-RTT
gathered ICE hole-punching, passive 1-hop non-transitive gap bridging, stateless cryptographic
UDP/TCP TURN (`rings-turn` + `turn_tcp`), and DHT-discovered anonymous Onion TURN
(`rings-turn-service`).

The overlay layer provides authenticated DID routing and session-keyed ECIES stream encryption
after a peer handshake, while the privacy layer provides anonymous Sphinx onion circuits that
bound what each relay can learn to its immediate predecessor and successor; see the
[security model](https://github.com/RingsNetwork/rings/blob/master/SECURITY.md#layer-contracts).

On top of the overlay, Rings gives applications a namespace-scoped protocol runtime. A
protocol is a pure state machine; its interpreter shell performs the side effects, and only
within its own namespace. Built-in protocols cover TCP/UDP relay, echo, Sphinx/AEZ onion exits
and composable Kleisli `invoke` pipelines, DID mail, and authoritative `<did>.<zone>` DNS relay;
custom protocols are registered under a namespace of their own.

Rings is written in Rust and compiles to native binaries and to WebAssembly, so the same node
runs in a terminal, in a browser tab, and inside a host that speaks C. This book is the
reference for all three; the [Guide](https://rings.rs/#guide) on the site is its short form.

## Where Rings fits

✅ supported · ❌ not provided. Qualifications are listed below the table.

| Network | Browser P2P | Structured P2P | Privacy layer | E2E encryption |
|---|:---:|:---:|:---:|:---:|
| **Rings** | ✅ | ✅ Chord | ✅ Separate layer | ✅¹ |
| **libp2p** | ✅ | ✅ Kademlia² | ❌ | ✅³ |
| **aMule / Kad** | ❌ | ✅ Kademlia | ❌ | ❌⁴ |
| **Nostr** | ❌ | ❌ | ❌ | ✅⁵ |
| **Nym mixnet** | ❌ | ❌ | ✅ Full mixnet path | ✅⁶ |
| **Tor** | ❌ | ❌ Relay network | ✅ Onion circuits | ✅⁷ |
| **I2P** | ❌ | ✅ netDb² | ✅ Tunnel network | ✅⁶ |
| **WebTorrent (browser)** | ✅ | ❌ | ❌ | ✅³ |

Browser P2P means the browser itself connects as a peer; a browser UI or gateway
client does not qualify. Structured P2P includes DHT-based discovery; it does not
imply that application traffic is routed through the DHT. Privacy means network
metadata protection, separate from payload encryption.

1. Rings authenticates every overlay message by DID signature and provides session-keyed ECIES E2E stream encryption after a peer handshake.
2. libp2p offers an optional Kademlia DHT. I2P uses a Kademlia-based netDb for discovery; messages travel through tunnels.
3. Encrypted peer connections: libp2p includes circuit-relayed connections; browser WebTorrent uses WebRTC/DTLS.
4. aMule protocol obfuscation is transport-level only. This row covers Kad; eD2k uses indexing servers.
5. Nostr supports encrypted direct messages, such as NIP-44 payloads, alongside public signed events.
6. Between Nym clients or I2P destinations; traffic to external services uses application-layer TLS/HTTPS.
7. Tor provides end-to-end encryption for onion services and pairs with HTTPS for external websites.

### Primary sources

<details>
<summary>Sources for the comparison</summary>

- **Rings:** [security model](https://github.com/RingsNetwork/rings/blob/master/SECURITY.md#layer-contracts).
- **libp2p:** [WebRTC](https://libp2p.io/docs/webrtc/), [Kademlia DHT specification](https://github.com/libp2p/specs/blob/master/kad-dht/README.md), [encrypted circuit-relay connections](https://libp2p.io/docs/circuit-relay/).
- **aMule:** [eD2k/Kad](https://wiki.amule.org/wiki/FAQ_eD2k-Kademlia), [browser remote control](https://wiki.amule.org/wiki/AMuleWeb), [protocol obfuscation](https://wiki.amule.org/wiki/AMule_is_slow). Obfuscation targets protocol classification rather than a secure E2E messaging contract.
- **Nostr:** [NIP-01 client/relay protocol](https://github.com/nostr-protocol/nips/blob/master/01.md), [NIP-44 encrypted payloads](https://github.com/nostr-protocol/nips/blob/master/44.md).
- **Nym:** [mixnet design](https://nym.com/nym-whitepaper.pdf), [browser SDK](https://nym.com/blog/introducing-the-nym-sdk-powerful-privacy-served-directly-to-your-browser), [client-to-client encryption](https://nym.com/blog/nym-gateways-gateways-to-privacy).
- **Tor:** [relay network](https://community.torproject.org/relay/types-of-relays/), [onion-service E2E encryption](https://community.torproject.org/onion-services/overview/), [HTTPS and exit traffic](https://support.torproject.org/about-tor/security/https-encryption-and-tor/).
- **I2P:** [Kademlia-based network database](https://i2p.net/en/docs/overview/network-database/), [tunnels and destination-to-destination encryption](https://i2p.net/en/docs/overview/intro/).
- **WebRTC standards:** [ICE, RFC 8445](https://www.rfc-editor.org/rfc/rfc8445), [IP address handling, RFC 8828](https://www.rfc-editor.org/rfc/rfc8828), [data channels, RFC 8831](https://www.rfc-editor.org/rfc/rfc8831), [DCEP, RFC 8832](https://www.rfc-editor.org/rfc/rfc8832).
- **WebTorrent (browser):** [browser-to-browser WebRTC and tracker discovery](https://webtorrent.io/faq), [WebRTC data-channel encryption](https://www.rfc-editor.org/rfc/rfc8831). The row covers browser peers, not the native client's DHT support.

Sources checked September 22, 2026.

</details>

## Choose a runtime

| Runtime | Start with |
|---|---|
| Native node | [Install](install-a-native-node.md), [Host a Native Node](host-a-native-node.md), [CLI](cli.md), and [Interactive Terminal UI (TUI)](tui.md) |
| Native services & gateways | [TURN & Onion TURN](turn-server.md), [Native Gateway](native-gateway.md), [DNS Relay](dns-relay.md), and [Mail Gateway](mail-gateway.md) |
| Browser (Wasm) node | [Build for Wasm](build-for-wasm.md) and [Browser Node and Extension](browser-node.md) |
| Another language | [Embed via C FFI](ffi.md) |
| An AI coding agent | [llms.txt](llms.md) |

If you are new to Rings, start with a native node: it is the shortest path to a running peer
and to the JSON-RPC [API](jsonrpc.md) every runtime shares.

## How it works

- [Architecture](advanced-topic/architecture.md): the layers and all 18 workspace crates.
- [Transport Abstraction](advanced-topic/transport.md) and [Wire Protocol & LZ4 Compression](advanced-topic/wire-protocol.md): decoupled transports, 0–8 step binary handshakes, and postcard + LZ4 framing (`WIRE_VERSION = 7`).
- [How handshake works](advanced-topic/handshake.md) and [Exchange SDP](advanced-topic/exchange-sdp.md): how two peers open a datachannel.
- [Onion Routing & Kleisli Pipelines](onion.md): Sphinx/AEZ circuits, `tcp`/`https`/`udp` exits, and composable `invoke` operations.
- [DHT - Network Layer](advanced-topic/chord.md): routing, authenticated CRDT storage, non-transitive bridging, and voluntary `Leave`.
- [Account Abstraction & Delegated Signing](advanced-topic/account-abstraction.md): DIDs and the 6 signature schemes behind them.
- [config.yaml](advanced-topic/config.yaml.md): every section of a native node's configuration.

## Beyond the book

- [Engineering Blog](https://rings.rs/blog/): deep dives on Onion TURN, Onion OP, Chord convergence, and algebraic correctness.
- [Rings whitepaper](https://rings.rs/papers/): the unified [Rings 1.0 specification](https://rings.rs/papers/rings/) and [DRanking 2.0 paper](https://rings.rs/papers/dranking/).
- [Security model](https://github.com/RingsNetwork/rings/blob/master/SECURITY.md): cryptographic identity and delegation, deployment models, and the contracts of the communication and privacy layers.
- [Roadmap](https://github.com/RingsNetwork/rings/blob/master/ROADMAP.md): where the network layer and the privacy layer are heading.
- [Source on GitHub](https://github.com/RingsNetwork/rings): the code, examples, and issues.
- [License](https://github.com/RingsNetwork/rings/blob/master/LICENSE): AGPL-3.0-only, so a product or hosted service built on Rings publishes its source; a commercial license for use outside those terms is available on request.
