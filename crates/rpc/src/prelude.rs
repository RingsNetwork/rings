/// Re-exported `reqwest` crate used by [`crate::jsonrpc::Client`].
///
/// On native targets (`std` feature), `reqwest` is compiled with
/// `rustls-tls-webpki-roots-no-provider`. Callers constructing raw `reqwest::Client` instances
/// outside [`crate::jsonrpc::Client`] must call [`crate::jsonrpc::ensure_default_tls_provider`]
/// beforehand unless the host application has already installed a process-wide `rustls`
/// `CryptoProvider`.
pub use reqwest;
