# Browser Node and Extension

The frontend at [rings.rs](https://rings.rs) is the same node compiled to WebAssembly and
wrapped in a Rust/Yew application. It runs as a web app, and the same build packages as a
Chrome extension. Its source lives in the standalone
[`RingsNetwork/rings-frontend`](https://github.com/RingsNetwork/rings-frontend) repository,
which tracks tagged `RingsNetwork/rings` releases.

## The hosted console

[rings.rs/#node](https://rings.rs/#node) is a browser node with a console around it. From top
to bottom:

1. **Settings** (`#node/settings`): the network id, ICE servers, stabilization interval, the
   name of the browser storage the node persists to, and the seed URL the node joins through
   (`https://node.rings.rs`, the public seed, by default; a native node's external API such
   as `http://127.0.0.1:50001` is the other suggestion). Node stores persist in IndexedDB under an
   exclusive Web Lock while UI preferences are kept in `localStorage`.
2. **Account**: the identity the node signs with. WebCrypto P-256 generates a key in the
   browser; MetaMask signs with EIP-191; Phantom signs with Ed25519. The node's DID is derived
   from the chosen account.
3. **Start**: builds the provider from the settings and account and starts listening.
4. **Connect**: through a seed node's HTTP endpoint (the same public handshake
   [`rings connect node`](cli.md#through-a-peers-http-endpoint) uses), or by hand with an SDP
   offer and answer pasted between two browsers.
5. **Topology**: the connected peers drawn on the Chord ring, with the node's own position.
6. **Workbench** (`#node/workbench`): the Onion Proxy panel builds privacy-layer routes through
   onion relays and exits and sends HTTPS requests over them; the Custom panel registers a
   namespace and sends and receives messages under it over the plain overlay, which routes and
   encrypts but does not hide the endpoints.
7. **WebView**: once the local onion gateway is ready, `/webview` browses target sites through
   onion loops, answered by a service worker the shell registers.

The shell is hash-routed (`#node`, `#node/settings`, `#node/workbench`, `#guide`), so every
screen has a URL.

## Run it locally

Install [Trunk](https://trunkrs.dev/) and the `wasm32-unknown-unknown` target, clone
`RingsNetwork/rings-frontend`, then:

```bash
git clone https://github.com/RingsNetwork/rings-frontend
cd rings-frontend
python3 scripts/ensure_upstream_rings.py
trunk serve --release true
```

Trunk prints the URL it serves. Run its checks from the `rings-frontend` root:

```bash
cargo check --target wasm32-unknown-unknown
cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings
cargo test --release --target wasm32-unknown-unknown
```

## Package the extension

The extension is the same application rewritten into a Chrome Manifest V3 package: a side
panel and options page over a retained offscreen node, a wallet bridge that asks Chrome to
inject a short-lived signing request into the active `http`/`https` tab for MetaMask and
Phantom, and the Onion WebView. From the `rings-frontend` root:

```bash
npm ci --ignore-scripts
npm run package:extension
```

The package is written to `dist-extension/`. Load that directory from
`chrome://extensions` with developer mode on; after each rebuild, click Reload there.

Two security guarantees of the package are deliberate. First, the wallet bridge signs directly
through an active wallet-enabled `http`/`https` tab where the browser wallet provider is injected,
requiring zero centralized bridge servers or third-party relays. Second, the hosted WebView
renders proxied documents inside a strict CSP `sandbox` without `allow-same-origin`, isolating
remote scripts in an opaque origin so static and server-rendered pages with rewritten subresources
browse safely without exposing same-origin gateway `fetch` or XHR surfaces (custom embedders that
require dynamic runtime requests can opt into `rings-webview`'s `browser` runtime-request bridge
below). The
[frontend README](https://github.com/RingsNetwork/rings-frontend/blob/main/README.md)
records both contracts in full, with the test suites that pin them.

## Onion WebView & `rings-webview` architecture

Both the web app (`/webview` backed by `rings-webview-service-worker.js`) and the Chrome MV3
extension (`extension-assets/webview_frame.html`) share the primitives in `crates/webview`:

- **Target validation (`TargetUrl`, `GatewayRoutePolicy`)**: validates target origins and rejects
  loopback, link-local, RFC 1918, and internal hostnames via `rings-network-policy`.
- **HTML/CSS rewriting (`lol_html`, `RewriteContext`)**: rewrites links, forms, stylesheets, and
  subresources so navigation remains inside the gateway prefix.
- **Virtual cookies & CORS (`CookieJar`, `HeaderPolicy`)**: isolates per-target cookies inside the
  gateway session and enforces strict CSP `sandbox` without `allow-same-origin` so untrusted
  remote scripts execute in an opaque origin away from node keys and IndexedDB stores (while
  `rings-webview`'s optional `browser` feature provides a dedicated runtime-request bridge with
  virtual `CookieJar` and CORS preflight validation for embedders).

## Embed the node in your own page

For your own application, skip the console and build the WebAssembly bindings from source;
[Build for Wasm](build-for-wasm.md) covers the custom build and browser `Provider` API, and
[Connect Rings Network](introduction/connect-rings-network.md) the ways a browser node joins.
