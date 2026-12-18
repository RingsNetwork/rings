//! C FFI host projection over the canonical [`Node`] kernel.
//!
//! Exposes `rings_node_*` C ABI functions for integrating a full Rings node into external host
//! languages (C, C++, Go, Python, Swift, Kotlin, Node.js):
//! 1. **Opaque Handle (`ProviderHandle`)**: Owns an `Arc<Node>` and a dedicated Tokio `Runtime`
//!    behind an incomplete C struct pointer released once via [`rings_node_provider_destroy`].
//! 2. **Application Routing**: [`Node::set_backend`] attaches the direct namespace router onto the
//!    swarm's application outlet; the built-in `"e2e"` extension buffers events for
//!    `takeE2eEvents`, and `dispatchDropCounters` reports router drop counts by reason.
//! 3. **C ABI Surface**: Constructors (`rings_node_new_provider_with_callback`,
//!    `rings_node_new_provider_with_serialized_config`), cooperative listener (`rings_node_listen`),
//!    internal JSON-RPC / local RPC dispatcher (`rings_node_request`), string deallocation
//!    (`rings_node_string_free`), and deterministic shutdown (`rings_node_provider_destroy`).
//!
//! See `examples/ffi/rings.py`, `examples/ffi/swift/Rings.swift`, and `crates/node/include/rings.h`.

use std::ffi::c_char;
use std::ffi::CStr;
use std::ffi::CString;
use std::future::Future;
use std::future::IntoFuture;
use std::path::PathBuf;
use std::ptr;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use rings_core::ecc::keys::SignatureAlgorithm;
use rings_core::lifecycle::StopSource;
use tokio::runtime::Runtime;

use super::Provider;
use super::ProviderStores;
use super::Signer;
use crate::error::Error;
use crate::error::Result;
use crate::native::stores::NodeStores;
use crate::node::Node;
use crate::node::NodeConfig;
use crate::online::OnlineNodeType;

/// Byte capacity passed to FFI signer callbacks: the widest supported account signature
/// (`SignatureAlgorithm::SlhDsaSha2_128s`, 7,856 bytes).
const FFI_MAX_SIGNATURE_LEN: usize = SignatureAlgorithm::SlhDsaSha2_128s.signature_len();

/// Opaque provider handle owned by the C ABI caller.
///
/// Projects directly over [`Node`] and its dedicated Tokio [`Runtime`], released once by
/// [`rings_node_provider_destroy`]. C callers must treat `ProviderHandle` as an incomplete type and
/// never inspect or copy its contents.
pub struct ProviderHandle {
    /// Canonical node kernel exposed across the C ABI.
    node: Arc<Node>,
    /// Dedicated Tokio runtime driving async operations for this handle.
    runtime: Arc<Runtime>,
    /// Cooperative stop source signalled when the handle is destroyed.
    stop: StopSource,
    /// Guard flag preventing duplicate listener threads from being spawned.
    listening: AtomicBool,
    /// Join handles for spawned background listener threads joined during shutdown.
    listener_threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl ProviderHandle {
    /// Wraps `node` and its dedicated `runtime` in an opaque FFI handle.
    fn new(node: Arc<Node>, runtime: Arc<Runtime>) -> Self {
        Self {
            node,
            runtime,
            stop: StopSource::new(),
            listening: AtomicBool::new(false),
            listener_threads: Mutex::new(Vec::new()),
        }
    }

    /// Dereferences a non-null C pointer to a live [`ProviderHandle`], returning `FFINulPtrError` if null.
    unsafe fn from_ptr<'a>(ptr: *const ProviderHandle) -> Result<&'a ProviderHandle> {
        if ptr.is_null() {
            return Err(Error::FFINulPtrError);
        }
        Ok(unsafe { &*ptr })
    }

    /// Spawns the background listener thread once if it has not already been started.
    fn spawn_listener(&self) -> Result<()> {
        if self
            .listening
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let node = Arc::clone(&self.node);
        let runtime = Arc::clone(&self.runtime);
        let stop = self.stop.token();
        let mut listener_threads = match self.listener_threads.lock() {
            Ok(guard) => guard,
            Err(_) => {
                self.listening.store(false, Ordering::Release);
                return Err(Error::Lock);
            }
        };
        let spawned = std::thread::Builder::new()
            .name("rings-ffi-listener".to_owned())
            .spawn(move || {
                runtime.block_on(async {
                    if let Err(error) = node.install_relay_onion_runtime() {
                        tracing::error!("FFI listen failed: {error}");
                        return;
                    }
                    node.listen_with(stop).await;
                })
            });
        match spawned {
            Ok(join_handle) => {
                listener_threads.push(join_handle);
                Ok(())
            }
            Err(error) => {
                self.listening.store(false, Ordering::Release);
                Err(Error::ExtensionError(format!(
                    "failed to spawn FFI listener thread: {error}"
                )))
            }
        }
    }

    /// Installs any configured relay onion runtime and attaches the direct extension namespace
    /// router onto the swarm's application outlet before any stored relay mail can drain.
    fn spawn_application(&self) -> Result<()> {
        let _entered = self.runtime.enter();
        self.node.install_relay_onion_runtime()?;
        self.node.set_backend()
    }

    /// Stops listener threads, closes the node cleanly, and drops the FFI handle.
    fn shutdown(self) {
        let Self {
            node,
            runtime,
            stop,
            listening: _,
            listener_threads,
        } = self;
        stop.request_stop();
        let listener_threads = match listener_threads.into_inner() {
            Ok(listener_threads) => listener_threads,
            Err(poisoned) => poisoned.into_inner(),
        };
        for listener_thread in listener_threads {
            if listener_thread.join().is_err() {
                tracing::warn!("FFI provider listener thread panicked during shutdown");
            }
        }
        close_node_before_runtime_shutdown(node, &runtime);
        // Invariant: joined listeners, the completed close thread, and the closed node have
        // released every intentional runtime clone. If an unexpected in-flight owner remains,
        // leaking the final Arc avoids dropping a Tokio runtime from an asynchronous/C-ABI path.
        match Arc::try_unwrap(runtime) {
            Ok(runtime) => runtime.shutdown_background(),
            Err(runtime) => {
                tracing::error!(
                    "FFI runtime still has owners after listener shutdown; leaking it to avoid a panic across the C ABI"
                );
                std::mem::forget(runtime);
            }
        }
    }
}

/// How long a destroy waits for the stores of a node that is still shared to be released
/// ([`close_node`]).
const FFI_STORE_RELEASE_TIMEOUT: Duration = Duration::from_secs(30);

/// Close `node` on `runtime` from a thread of its own before the runtime shuts down
/// ([`Node::close_owned`]): its tasks end, every connection is closed, measurements are flushed,
/// and its stores are released (#1085, #1098).
fn close_node_before_runtime_shutdown(node: Arc<Node>, runtime: &Arc<Runtime>) {
    let runtime = Arc::clone(runtime);
    let close_thread = std::thread::Builder::new()
        .name("rings-ffi-provider-close".to_owned())
        .spawn(move || runtime.block_on(close_node(node)));
    match close_thread {
        Ok(close_thread) => match close_thread.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "failed to close the FFI provider during shutdown");
            }
            Err(_) => {
                tracing::warn!("FFI provider close thread panicked during shutdown");
            }
        },
        Err(error) => {
            tracing::warn!(%error, "failed to start the FFI provider close thread during shutdown");
        }
    }
}

/// Close `node` and await the release of its stores.
async fn close_node(node: Arc<Node>) -> Result<()> {
    match node.close_owned().await {
        Err(Error::ProviderStillShared { released }) => {
            tracing::error!("the FFI provider is still shared at destroy; awaiting its stores");
            match tokio::time::timeout(FFI_STORE_RELEASE_TIMEOUT, released.clone().into_future())
                .await
            {
                Ok(()) => Ok(()),
                Err(_) => Err(Error::ProviderStillShared { released }),
            }
        }
        closed => closed,
    }
}

/// Converts opened native [`NodeStores`] into [`ProviderStores`].
fn provider_stores_from_node(stores: NodeStores) -> ProviderStores {
    ProviderStores {
        entry: Some(stores.data),
        relay: Some(stores.relay),
        removals: Some(stores.removals),
        measure: Some(stores.measure),
        guards: Some(stores.guards),
        replay: Some(stores.replay),
        released: stores.released,
    }
}

/// Spawns the dedicated FFI initialization thread, opens `storage_root` stores, builds [`Node`]
/// from `make_config`, installs application routing, and returns a raw [`ProviderHandle`] pointer.
fn spawn_ffi_handle<F, Fut>(storage_root: PathBuf, make_config: F) -> Result<*mut ProviderHandle>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<NodeConfig>>,
{
    let creation = std::thread::Builder::new()
        .name("rings-ffi-provider-init".to_owned())
        .spawn(move || -> Result<(Arc<Node>, Arc<Runtime>)> {
            let runtime = Arc::new(Runtime::new().map_err(|error| {
                Error::ExtensionError(format!("failed to create runtime: {error}"))
            })?);
            let node = runtime.block_on(async {
                let config = make_config().await?.online_node_type(OnlineNodeType::Ffi);
                let stores = NodeStores::open_under(&storage_root).await?;
                Provider::build_node_with_stores(config, provider_stores_from_node(stores), None)
                    .await
            })?;
            Ok((node, runtime))
        })
        .map_err(|error| {
            Error::ExtensionError(format!("failed to start FFI provider runtime: {error}"))
        })?;
    let (node, runtime) = creation.join().map_err(|_| {
        Error::ExtensionError("FFI provider initialization thread panicked".to_owned())
    })??;
    let handle = ProviderHandle::new(node, runtime);
    if let Err(error) = handle.spawn_application() {
        handle.shutdown();
        return Err(error);
    }
    Ok(Box::into_raw(Box::new(handle)))
}

/// Start message listening and stabilization.
///
/// Launches a cooperative listener thread owned by the provider handle, stopped and joined by
/// [`rings_node_provider_destroy`].
///
/// # Safety
///
/// `provider_ptr` must be null or a live handle returned by
/// [`rings_node_new_provider_with_callback`] or [`rings_node_new_provider_with_serialized_config`].
/// A destroyed handle must not be used again.
#[no_mangle]
pub unsafe extern "C" fn rings_node_listen(provider_ptr: *const ProviderHandle) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let provider = match unsafe { ProviderHandle::from_ptr(provider_ptr) } {
            Ok(provider) => provider,
            Err(error) => {
                tracing::error!("FFI listen failed: {error}");
                return;
            }
        };
        if let Err(error) = provider.spawn_listener() {
            tracing::error!("FFI listen failed: {error}");
        }
    }))
    .is_err()
    {
        let _ = std::panic::catch_unwind(|| {
            tracing::error!("FFI listen panicked across C ABI boundary");
        });
    }
}

/// Request internal JSON-RPC / local RPC API.
///
/// Returns a newly allocated UTF-8 JSON string on success. Call [`rings_node_string_free`]
/// exactly once for every non-null returned pointer.
///
/// # Safety
///
/// * `provider_ptr` must be null or a live handle returned by
///   [`rings_node_new_provider_with_callback`] or
///   [`rings_node_new_provider_with_serialized_config`]. A destroyed handle must not be used again.
/// * `method` and `params` must be valid null-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn rings_node_request(
    provider_ptr: *const ProviderHandle,
    method: *const c_char,
    params: *const c_char,
) -> *mut c_char {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<*mut c_char> {
        let handle = unsafe { ProviderHandle::from_ptr(provider_ptr) }?;

        let method = unsafe { c_char_to_string(method) }?;
        let params = unsafe { c_char_to_string(params) }?;
        let params = serde_json::from_str(&params)?;

        let ret = if tokio::runtime::Handle::try_current().is_err() {
            handle
                .runtime
                .block_on(handle.node.request_internal(method, params))?
        } else {
            let node = Arc::clone(&handle.node);
            let runtime = Arc::clone(&handle.runtime);
            std::thread::scope(|scope| {
                scope
                    .spawn(move || runtime.block_on(node.request_internal(method, params)))
                    .join()
                    .map_err(|_| Error::ExtensionError("FFI request thread panicked".to_string()))
            })??
        };
        let ret = serde_json::to_string(&ret)?;
        Ok(CString::new(ret)?.into_raw())
    })) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tracing::error!("FFI Request failed, cause by: {:?}", e);
            }));
            ptr::null_mut()
        }
        Err(_) => {
            let _ = std::panic::catch_unwind(|| {
                tracing::error!("FFI Request panicked across C ABI boundary");
            });
            ptr::null_mut()
        }
    }
}

/// Free a string returned by [`rings_node_request`].
///
/// Passing null is a no-op. Passing any pointer not returned by [`rings_node_request`], or
/// freeing the same pointer twice, is undefined behavior.
///
/// # Safety
///
/// `value` must be null or a pointer returned by [`rings_node_request`] that has not already been
/// freed.
#[no_mangle]
pub unsafe extern "C" fn rings_node_string_free(value: *mut c_char) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if value.is_null() {
            return;
        }
        drop(unsafe { CString::from_raw(value) });
    }))
    .is_err()
    {
        let _ = std::panic::catch_unwind(|| {
            tracing::error!("FFI string_free panicked across C ABI boundary");
        });
    }
}

/// Destroy a provider handle returned by [`rings_node_new_provider_with_callback`] or
/// [`rings_node_new_provider_with_serialized_config`].
///
/// Passing null is a no-op. Requests cooperative listener shutdown, joins listener threads started
/// through [`rings_node_listen`], and closes the node ([`Node::close_owned`]), even when listening
/// never started: its tasks end, every connection is closed, its measurement state is flushed, and
/// every store under its `storage_path` is released (#1085). The pointer is invalid after this call.
///
/// # Safety
///
/// `provider_ptr` must be null or a live handle returned by one of the FFI constructors. It must
/// be destroyed exactly once and must not be used concurrently by other FFI calls while destruction
/// runs.
#[no_mangle]
pub unsafe extern "C" fn rings_node_provider_destroy(provider_ptr: *mut ProviderHandle) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if provider_ptr.is_null() {
            return;
        }
        let provider = unsafe { Box::from_raw(provider_ptr) };
        provider.shutdown();
    }))
    .is_err()
    {
        let _ = std::panic::catch_unwind(|| {
            tracing::error!("FFI provider_destroy panicked across C ABI boundary");
        });
    }
}

/// Wraps a C ABI signer callback into a checked Rust synchronous signer closure.
fn wrapped_signer(
    signer: extern "C" fn(*const c_char, *mut c_char, usize) -> usize,
) -> impl Fn(String) -> Result<Vec<u8>> {
    move |data: String| -> Result<Vec<u8>> {
        let c_data = CString::new(data).map_err(|error| {
            tracing::error!("FFI signer input contains nul byte: {error}");
            Error::InvalidAuthData
        })?;
        let mut sig = [0_u8; FFI_MAX_SIGNATURE_LEN];
        let sig_ptr = sig.as_mut_ptr().cast::<c_char>();
        let written = signer(c_data.as_ptr(), sig_ptr, sig.len());
        let Some(written_bytes) = sig.get(..written).filter(|bytes| !bytes.is_empty()) else {
            tracing::error!(
                written,
                capacity = sig.len(),
                "FFI signer returned invalid written signature length"
            );
            return Err(Error::InvalidAuthData);
        };
        Ok(written_bytes.to_vec())
    }
}

/// Create a new [`ProviderHandle`] with an external signer callback, keeping durable stores under
/// `storage_path` ([`NodeStores::open_under`], #1022, #1039).
///
/// # Safety
///
/// String pointers, `storage_path` included, must be valid null-terminated UTF-8 strings, and
/// `signer` must be non-null. `signer` receives `(proof, out, out_cap)` where `out_cap` is 7856
/// bytes ([`FFI_MAX_SIGNATURE_LEN`], the widest supported signature), must write at most `out_cap`
/// signature bytes matching `account_type` (65 for `eip191`/`secp256k1`/`bip137`, 64 for
/// `ed25519`/`secp256r1`, 96 for `bls12-381`, 2420 for `ml-dsa-44`, 7856 for `slh-dsa-sha2-128s`)
/// into `out`, and must return the written byte count (`0` on failure). Returns NULL when creation
/// fails. The returned handle must be released exactly once with [`rings_node_provider_destroy`].
#[no_mangle]
pub unsafe extern "C" fn rings_node_new_provider_with_callback(
    network_id: u32,
    ice_server: *const c_char,
    stabilize_interval: u64,
    account: *const c_char,
    account_type: *const c_char,
    storage_path: *const c_char,
    signer: Option<extern "C" fn(*const c_char, *mut c_char, usize) -> usize>,
) -> *mut ProviderHandle {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<*mut ProviderHandle> {
            let signer = signer.ok_or(Error::FFINulPtrError)?;
            let ice = unsafe { c_char_to_string(ice_server) }?;
            let acc = unsafe { c_char_to_string(account) }?;
            let acc_ty = unsafe { c_char_to_string(account_type) }?;
            let storage_root = PathBuf::from(unsafe { c_char_to_string(storage_path) }?);

            spawn_ffi_handle(storage_root, move || async move {
                let delegatee_key = Provider::mint_delegatee_key(
                    acc,
                    acc_ty,
                    Signer::Sync(Box::new(wrapped_signer(signer))),
                )
                .await?;
                Ok(NodeConfig::new(
                    network_id,
                    ice,
                    delegatee_key,
                    stabilize_interval,
                ))
            })
        },
    )) {
        Ok(Ok(provider_ptr)) => provider_ptr,
        Ok(Err(error)) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tracing::error!("FFI provider creation failed: {error}");
            }));
            ptr::null_mut()
        }
        Err(_) => {
            let _ = std::panic::catch_unwind(|| {
                tracing::error!("FFI provider creation panicked across C ABI boundary");
            });
            ptr::null_mut()
        }
    }
}

/// Create a new [`ProviderHandle`] from a serialized YAML or JSON [`NodeConfig`] document
/// (including optional `network: { kind, params }` transport configuration, `udp_port_min` /
/// `udp_port_max`, onion policy, and origin quotas) and a durable `storage_path` (#1291).
///
/// # Safety
///
/// `serialized_config` and `storage_path` must be valid null-terminated UTF-8 strings. Returns
/// NULL when configuration parsing or node creation fails. The returned handle must be released
/// exactly once with [`rings_node_provider_destroy`].
#[no_mangle]
pub unsafe extern "C" fn rings_node_new_provider_with_serialized_config(
    serialized_config: *const c_char,
    storage_path: *const c_char,
) -> *mut ProviderHandle {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<*mut ProviderHandle> {
            let config_text =
                zeroize::Zeroizing::new(unsafe { c_char_to_string(serialized_config) }?);
            let storage_root = PathBuf::from(unsafe { c_char_to_string(storage_path) }?);
            let parsed_config = NodeConfig::from_str(&config_text);
            // Zeroize the raw serialized config buffer immediately after parsing so session
            // secret key material does not linger on the heap.
            drop(config_text);
            let config = parsed_config?;
            spawn_ffi_handle(storage_root, move || async move { Ok(config) })
        },
    )) {
        Ok(Ok(provider_ptr)) => provider_ptr,
        Ok(Err(error)) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &error {
                Error::SerdeYamlError(_) => {
                    tracing::error!(
                        code = error.code(),
                        "FFI serialized provider creation failed: invalid YAML/JSON configuration syntax or schema"
                    );
                }
                _ => {
                    tracing::error!(
                        code = error.code(),
                        "FFI serialized provider creation failed: {error}"
                    );
                }
            }));
            ptr::null_mut()
        }
        Err(_) => {
            let _ = std::panic::catch_unwind(|| {
                tracing::error!("FFI serialized provider creation panicked across C ABI boundary");
            });
            ptr::null_mut()
        }
    }
}

/// Converts a non-null NUL-terminated C UTF-8 string pointer into an owned Rust `String`.
///
/// # Safety
/// If `ptr` is non-null, it must point to a valid NUL-terminated C string readable for the
/// duration of this call (#1444).
unsafe fn c_char_to_string(ptr: *const c_char) -> Result<String> {
    if ptr.is_null() {
        return Err(Error::FFINulPtrError);
    }
    let c_str: &CStr = unsafe { CStr::from_ptr(ptr) };
    String::from_utf8(c_str.to_owned().into()).map_err(Error::FFIFromUtf8Error)
}

#[cfg(test)]
#[path = "ffi_tests.rs"]
mod tests;
