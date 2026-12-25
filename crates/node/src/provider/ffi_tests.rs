use std::ffi::CStr;
use std::ffi::CString;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::signers::eip191;
use rings_core::ecc::SecretKey;
use rings_core::measure::MeasureError;
use rings_core::storage::KvStorageInterface;
use rings_measure::MeasurementSnapshot;

use super::*;

const TEST_ACCOUNT: &str = "0x11E807fcc88dD319270493fB2e822e388Fe36ab0";
const TEST_SECRET_KEY: &str = "65860affb4b570dba06db294aa7c676f68e04a5bf2721243ad3cbc05a79c68c0";

#[derive(Clone, Default)]
struct ObservedMeasureStorage {
    value: Arc<Mutex<Option<MeasurementSnapshot<Did>>>>,
}

fn poisoned_measure_storage() -> rings_core::storage::Error {
    std::io::Error::other("observed measurement storage mutex poisoned").into()
}

#[async_trait]
impl KvStorageInterface<MeasurementSnapshot<Did>> for ObservedMeasureStorage {
    async fn get(
        &self,
        _key: &str,
    ) -> rings_core::storage::Result<Option<MeasurementSnapshot<Did>>> {
        self.value
            .lock()
            .map(|value| value.clone())
            .map_err(|_| poisoned_measure_storage())
    }

    async fn put(
        &self,
        _key: &str,
        value: &MeasurementSnapshot<Did>,
    ) -> rings_core::storage::Result<()> {
        *self.value.lock().map_err(|_| poisoned_measure_storage())? = Some(value.clone());
        Ok(())
    }

    async fn get_all(
        &self,
    ) -> rings_core::storage::Result<Vec<(String, MeasurementSnapshot<Did>)>> {
        Ok(Vec::new())
    }

    async fn remove(&self, _key: &str) -> rings_core::storage::Result<()> {
        *self.value.lock().map_err(|_| poisoned_measure_storage())? = None;
        Ok(())
    }

    async fn clear(&self) -> rings_core::storage::Result<()> {
        *self.value.lock().map_err(|_| poisoned_measure_storage())? = None;
        Ok(())
    }

    async fn count(&self) -> rings_core::storage::Result<u32> {
        self.value
            .lock()
            .map(|value| u32::from(value.is_some()))
            .map_err(|_| poisoned_measure_storage())
    }
}

extern "C" fn test_signer(data: *const c_char, output: *mut c_char, capacity: usize) -> usize {
    if data.is_null() || output.is_null() {
        return 0;
    }
    let data = unsafe { CStr::from_ptr(data) };
    let key = SecretKey::try_from(TEST_SECRET_KEY).expect("valid test key");
    let signature = eip191::sign_raw(&key, data.to_bytes()).expect("valid test signature");
    assert!(capacity >= signature.len());
    unsafe {
        std::ptr::copy_nonoverlapping(signature.as_ptr().cast::<c_char>(), output, signature.len());
    }
    signature.len()
}

const TEST_ED25519_SEED: [u8; 32] = [0x42; 32];

fn test_ed25519_account_and_did() -> (String, Did) {
    let secret = rings_core::ecc::keys::Ed25519SecretKey::from_bytes(TEST_ED25519_SEED);
    let pubkey = secret.public_key().expect("valid Ed25519 public key");
    let entity = pubkey.to_base58_string().expect("base58 Ed25519 entity");
    let did = rings_core::ecc::keys::VerificationPublicKey::Ed25519(pubkey).did();
    (entity, did)
}

extern "C" fn test_ed25519_signer(
    data: *const c_char,
    output: *mut c_char,
    capacity: usize,
) -> usize {
    if data.is_null() || output.is_null() {
        return 0;
    }
    let data = unsafe { CStr::from_ptr(data) };
    let secret = rings_core::ecc::keys::Ed25519SecretKey::from_bytes(TEST_ED25519_SEED);
    let signature = secret
        .sign_raw(data.to_bytes())
        .expect("valid Ed25519 signature");
    assert_eq!(signature.len(), 64);
    assert!(capacity >= signature.len());
    unsafe {
        std::ptr::copy_nonoverlapping(signature.as_ptr().cast::<c_char>(), output, signature.len());
    }
    signature.len()
}

extern "C" fn test_ed25519_signer_65_bytes(
    data: *const c_char,
    output: *mut c_char,
    capacity: usize,
) -> usize {
    let written = test_ed25519_signer(data, output, capacity);
    if written == 0 || capacity < 65 {
        return 0;
    }
    unsafe { *output.add(64) = 0 };
    65
}

extern "C" fn test_ed25519_signer_63_bytes(
    data: *const c_char,
    output: *mut c_char,
    capacity: usize,
) -> usize {
    let written = test_ed25519_signer(data, output, capacity);
    written.saturating_sub(1)
}

extern "C" fn test_signer_zero_bytes(
    _data: *const c_char,
    _output: *mut c_char,
    _capacity: usize,
) -> usize {
    0
}

extern "C" fn test_signer_over_capacity(
    _data: *const c_char,
    _output: *mut c_char,
    capacity: usize,
) -> usize {
    capacity + 1
}

fn c_string(value: &str) -> CString {
    CString::new(value).expect("test string has no nul bytes")
}

fn request(handle: *const ProviderHandle, method: &str, params: &str) -> String {
    let method = c_string(method);
    let params = c_string(params);
    let response = unsafe { rings_node_request(handle, method.as_ptr(), params.as_ptr()) };
    assert!(!response.is_null());
    let response_string = unsafe { CStr::from_ptr(response) }
        .to_str()
        .expect("response is utf-8")
        .to_owned();
    unsafe { rings_node_string_free(response) };
    response_string
}

/// A fresh storage root under the system temporary directory, as a path and a C string.
fn storage_root() -> (std::path::PathBuf, CString) {
    let root = std::env::temp_dir().join(format!("rings-ffi-{}", uuid::Uuid::new_v4()));
    let c_root = c_string(&root.to_string_lossy());
    (root, c_root)
}

/// Create, use and destroy a provider three times over one storage root: each run reopens
/// the stores the previous one left there (#1022), which its destroy released (#1085).
#[test]
fn test_ffi_provider_handle_create_listen_request_destroy_cycles() {
    let (root, storage_path) = storage_root();
    for _ in 0..3 {
        let ice_server = c_string("stun://stun.l.google.com");
        let account = c_string(TEST_ACCOUNT);
        let account_type = c_string("eip191");
        let handle = unsafe {
            rings_node_new_provider_with_callback(
                0,
                ice_server.as_ptr(),
                1,
                account.as_ptr(),
                account_type.as_ptr(),
                storage_path.as_ptr(),
                Some(test_signer),
            )
        };
        assert!(!handle.is_null());

        unsafe { rings_node_listen(handle) };
        let did_response = request(handle, "nodeDid", "{}");
        let did_response: serde_json::Value =
            serde_json::from_str(&did_response).expect("nodeDid response is json");
        let did = did_response
            .get("did")
            .and_then(serde_json::Value::as_str)
            .expect("nodeDid response contains did");
        assert!(did.eq_ignore_ascii_case(TEST_ACCOUNT));
        let events_response = request(handle, "takeE2eEvents", "{}");
        assert!(events_response.contains("\"events\":[]"));
        assert!(events_response.contains("\"dropped\":0"));
        let drops_response = request(handle, "dispatchDropCounters", "{}");
        assert!(drops_response.contains("\"queueFull\":0"));
        let horizon_before: serde_json::Value =
            serde_json::from_str(&request(handle, "signingHorizon", "{}"))
                .expect("signingHorizon json");
        assert_eq!(
            horizon_before
                .get("signs_now")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            crate::registration::default_online_node_type(),
            OnlineNodeType::Native,
            "enabling the ffi cargo feature must not taint native OnlineNodeType defaults"
        );

        let weak_node = {
            let provider_ref =
                unsafe { ProviderHandle::from_ptr(handle) }.expect("provider handle is non-null");
            Arc::downgrade(&provider_ref.node)
        };
        unsafe { rings_node_provider_destroy(handle) };
        assert!(
            weak_node.upgrade().is_none(),
            "destroy must release the node callback reference cycle"
        );
    }
    assert!(root.join("transaction-replay").is_dir());
    assert!(root.join("relay-inbox").is_dir());
    assert!(root.join("dht-removals").is_dir());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn test_ffi_provider_ed25519_account_create_request_destroy() {
    let (entity, expected_did) = test_ed25519_account_and_did();
    let (root, storage_path) = storage_root();
    let ice_server = c_string("stun://stun.l.google.com");
    let account = c_string(&entity);
    let account_type = c_string("ed25519");
    let handle = unsafe {
        rings_node_new_provider_with_callback(
            0,
            ice_server.as_ptr(),
            1,
            account.as_ptr(),
            account_type.as_ptr(),
            storage_path.as_ptr(),
            Some(test_ed25519_signer),
        )
    };
    assert!(!handle.is_null(), "Ed25519 FFI provider must construct");

    let did_response: serde_json::Value =
        serde_json::from_str(&request(handle, "nodeDid", "{}")).expect("nodeDid json");
    let did = did_response
        .get("did")
        .and_then(serde_json::Value::as_str)
        .expect("nodeDid contains did");
    assert!(did.eq_ignore_ascii_case(&expected_did.to_string()));

    unsafe { rings_node_provider_destroy(handle) };
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn test_ffi_provider_rejects_invalid_signature_lengths_and_null_signer() {
    let (entity, _) = test_ed25519_account_and_did();
    let ice_server = c_string("stun://stun.l.google.com");
    let account = c_string(&entity);
    let account_type = c_string("ed25519");

    let bad_signers: [Option<extern "C" fn(*const c_char, *mut c_char, usize) -> usize>; 5] = [
        None,
        Some(test_ed25519_signer_65_bytes),
        Some(test_ed25519_signer_63_bytes),
        Some(test_signer_zero_bytes),
        Some(test_signer_over_capacity),
    ];

    for signer in bad_signers {
        let (root, storage_path) = storage_root();
        let handle = unsafe {
            rings_node_new_provider_with_callback(
                0,
                ice_server.as_ptr(),
                1,
                account.as_ptr(),
                account_type.as_ptr(),
                storage_path.as_ptr(),
                signer,
            )
        };
        assert!(
            handle.is_null(),
            "invalid FFI signature length or null signer must fail provider construction"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn test_ffi_free_functions_accept_null() {
    unsafe {
        rings_node_string_free(ptr::null_mut());
        rings_node_provider_destroy(ptr::null_mut());
    }
}

#[tokio::test]
async fn test_ffi_provider_creation_and_destroy_are_safe_inside_tokio() {
    let ice_server = c_string("stun://stun.l.google.com");
    let account = c_string(TEST_ACCOUNT);
    let account_type = c_string("eip191");
    let (root, storage_path) = storage_root();
    let handle = unsafe {
        rings_node_new_provider_with_callback(
            0,
            ice_server.as_ptr(),
            1,
            account.as_ptr(),
            account_type.as_ptr(),
            storage_path.as_ptr(),
            Some(test_signer),
        )
    };

    assert!(!handle.is_null());
    unsafe { rings_node_provider_destroy(handle) };
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn test_ffi_destroy_without_listen_flushes_dirty_measurements() {
    let runtime = Arc::new(Runtime::new().expect("test runtime must initialize"));
    let storage = ObservedMeasureStorage::default();
    let node = runtime
        .block_on(async {
            let delegatee_key = DelegateeKey::new_with_seckey(&SecretKey::random())?;
            let config = NodeConfig::new(
                0,
                "stun://stun.l.google.com:19302".to_owned(),
                delegatee_key,
                1,
            );
            Provider::build_node_with_stores(
                config,
                ProviderStores {
                    measure: Some(Box::new(storage.clone())),
                    ..ProviderStores::default()
                },
                None,
            )
            .await
        })
        .expect("test node must initialize");
    let peer: Did = SecretKey::random().address().into();
    runtime
        .block_on(node.record_authenticated_measurement_for_test(peer))
        .expect("test mutation must be applied");
    ProviderHandle::new(node, runtime).shutdown();

    let snapshot = storage
        .value
        .lock()
        .expect("observed storage mutex must remain available")
        .clone()
        .expect("destroy must flush the dirty measurement snapshot");
    let ledger = rings_measure::MeasurementLedger::from_snapshot(snapshot)
        .unwrap_or_else(|error: MeasureError| panic!("flushed snapshot must validate: {error}"));
    let record = ledger
        .record(&peer)
        .expect("authenticated test measurement must be retained");
    assert_eq!(record.reliability().stored_evidence().connected, 1);
}

#[test]
fn test_ffi_new_provider_with_serialized_config_supports_tagged_network_descriptor() {
    let delegatee_key =
        DelegateeKey::new_with_seckey(&SecretKey::random()).expect("valid delegatee key");
    let serialized_yaml = format!(
        "network_id: 0\n\
         delegatee_key: \"{}\"\n\
         stabilize_interval: 1\n\
         network:\n  \
           kind: webrtc\n  \
           params:\n    \
             ice_servers: stun://stun.l.google.com:19302\n    \
             udp_port_min: 52000\n    \
             udp_port_max: 52010\n",
        delegatee_key.dump().expect("dump delegatee key").as_str()
    );
    let cfg_cstr = c_string(&serialized_yaml);
    let (root, storage_path) = storage_root();
    let handle = unsafe {
        rings_node_new_provider_with_serialized_config(cfg_cstr.as_ptr(), storage_path.as_ptr())
    };
    assert!(
        !handle.is_null(),
        "rings_node_new_provider_with_serialized_config must accept tagged network config"
    );
    let has_onion_client_only = {
        let provider_ref =
            unsafe { ProviderHandle::from_ptr(handle) }.expect("provider handle is non-null");
        provider_ref
            .node
            .extensions()
            .contains(crate::onion::circuit::ONION_CIRCUIT_NAMESPACE)
    };
    assert!(
        !has_onion_client_only,
        "client-only FFI node must not install the onion relay namespace"
    );
    unsafe { rings_node_provider_destroy(handle) };
    let _ = std::fs::remove_dir_all(root);

    let relay_yaml = format!("{serialized_yaml}advertise_onion_relay: true\n");
    let relay_cfg_cstr = c_string(&relay_yaml);
    let (relay_root, relay_storage_path) = storage_root();
    let relay_handle = unsafe {
        rings_node_new_provider_with_serialized_config(
            relay_cfg_cstr.as_ptr(),
            relay_storage_path.as_ptr(),
        )
    };
    assert!(
        !relay_handle.is_null(),
        "relay serialized config must initialize"
    );
    let has_onion_relay = {
        let provider_ref = unsafe { ProviderHandle::from_ptr(relay_handle) }
            .expect("relay provider handle is non-null");
        provider_ref
            .node
            .extensions()
            .contains(crate::onion::circuit::ONION_CIRCUIT_NAMESPACE)
    };
    assert!(
        has_onion_relay,
        "relay FFI node must register ONION_CIRCUIT_NAMESPACE before claiming the app inbox"
    );
    unsafe { rings_node_provider_destroy(relay_handle) };
    let _ = std::fs::remove_dir_all(relay_root);
}
