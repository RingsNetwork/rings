use bytes::Bytes;
#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
use num_bigint::BigUint;

use crate::delegation::DelegateeKey;
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
use crate::dht::entry::inbox::HeldMessage;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryDot;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::EntryVersion;
use crate::dht::entry::PlacedEntry;
#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
use crate::dht::topology;
use crate::dht::Did;
use crate::ecc::keccak256;
use crate::ecc::SecretKey;
use crate::error::Result;
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
use crate::message::Message;
use crate::message::MessageCategory;
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
use crate::message::MessagePayload;
use crate::message::MessageSigner;
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
use crate::swarm::transport::SwarmTransport;
use crate::swarm::Swarm;
use crate::utils::get_epoch_ms;

/// Overlay every test fixture signs for and verifies against.
pub(crate) const TEST_NETWORK_ID: u32 = 0;

/// Build the transport fixture used by `rings-core`'s own unit and integration tests via
/// [`rings_transport::network_config::TransportNetworkConfig`].
pub(crate) fn test_transport(
    traversal_servers: &str,
) -> rings_transport::core::transport::SharedTransport {
    let cfg =
        rings_transport::network_config::TransportNetworkConfig::new(traversal_servers, None, None);
    #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
    {
        cfg.build_dummy_transport(Some(traversal_servers))
    }
    #[cfg(not(all(feature = "dummy", not(target_family = "wasm"))))]
    {
        cfg.build_shared_transport(Some(traversal_servers))
    }
}

/// A delegatee key delegated for `ttl_ms` by a fresh account: with a small `ttl_ms`, a delegation
/// that expires under a clock advanced past it.
pub(crate) fn delegatee_key_with_ttl(ttl_ms: u64) -> Result<crate::delegation::DelegateeKey> {
    let account = crate::ecc::SecretKey::random();
    let delegator_did: Did = account.address().into();
    let builder = crate::delegation::DelegationBuilder::new(
        delegator_did.to_string(),
        "secp256k1".to_string(),
    )
    .set_ttl(ttl_ms);
    let sig = account.sign(&builder.unsigned_proof()?)?.to_vec();
    Ok(builder.set_delegator_signature(sig).build()?)
}

/// One SplitMix64 step: the deterministic generator behind every seeded test walk.
pub(crate) fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut mixed = state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

/// Retention bound far enough ahead that a fixture stays live for a whole test.
const FIXTURE_RETENTION_MS: u128 = 60 * 60 * 1_000;

/// Registry of deterministic delegated signing keys used by DHT data-entry test fixtures.
struct TestDataSigners {
    /// Cached keys indexed by small integer seed.
    by_seed: std::collections::BTreeMap<u32, DelegateeKey>,
    /// Cached keys indexed by their derived delegator DID.
    by_did: std::collections::BTreeMap<Did, DelegateeKey>,
}

/// Global mutex-guarded cache of deterministic test data signers.
fn test_data_signers() -> &'static std::sync::Mutex<TestDataSigners> {
    static SIGNERS: std::sync::OnceLock<std::sync::Mutex<TestDataSigners>> =
        std::sync::OnceLock::new();
    SIGNERS.get_or_init(|| {
        std::sync::Mutex::new(TestDataSigners {
            by_seed: std::collections::BTreeMap::new(),
            by_did: std::collections::BTreeMap::new(),
        })
    })
}

/// Deterministic delegated test key for `seed`, cached across calls so signing fixtures is fast.
pub(crate) fn test_data_key(seed: u32) -> DelegateeKey {
    let mut guard = test_data_signers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.by_seed.get(&seed) {
        return existing.clone();
    }
    let mut material = [0u8; 36];
    material[..20].copy_from_slice(b"rings-test-data-key:");
    material[20..24].copy_from_slice(&seed.to_be_bytes());
    let digest = keccak256(&material);
    let sk = SecretKey::from_bytes(digest).expect("keccak256 seed yields valid secp256k1 key");
    material[24..28].copy_from_slice(&1u32.to_be_bytes());
    let delegatee_sk = SecretKey::from_bytes(keccak256(&material))
        .expect("keccak256 delegatee seed yields valid secp256k1 key");
    let key = DelegateeKey::from_test_keys(&sk, delegatee_sk, 0, u64::MAX / 2)
        .expect("deterministic test delegation");
    guard.by_did.insert(key.delegator_did(), key.clone());
    guard.by_seed.insert(seed, key.clone());
    key
}

/// Deterministic delegator DID of [`test_data_key`]`(seed)`.
#[allow(dead_code)]
pub(crate) fn test_data_did(seed: u32) -> Did {
    test_data_key(seed).delegator_did()
}

/// Look up a cached [`DelegateeKey`] for `writer`, or map a small synthetic test DID (`< 65536`)
/// if registered.
pub(crate) fn lookup_test_data_key(writer: Did) -> Option<DelegateeKey> {
    let guard = test_data_signers()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.by_did.get(&writer).cloned()
}

/// Resolve any test `writer` DID (either a registered [`test_data_did`] or a synthetic small
/// integer `Did::from(seed)`) to a deterministic [`DelegateeKey`].
pub(crate) fn resolve_test_data_key(writer: Did) -> Option<DelegateeKey> {
    if let Some(key) = lookup_test_data_key(writer) {
        return Some(key);
    }
    let bytes = writer.as_bytes();
    if bytes.get(..16) == Some(&[0u8; 16]) {
        let tail: [u8; 4] = bytes.get(16..20)?.try_into().ok()?;
        let seed = u32::from_be_bytes(tail);
        if seed != 0 {
            return Some(test_data_key(seed));
        }
    }
    None
}

/// Attach cryptographic [`SignedDataMutation`](crate::dht::entry::SignedDataMutation) proofs to a
/// stamped test `EntryOperation` using `key` at `now_ms`.
pub(crate) fn sign_data_operation(
    op: EntryOperation,
    key: &DelegateeKey,
    now_ms: u128,
) -> Result<EntryOperation> {
    op.with_author_proofs(
        key.delegator_did(),
        MessageSigner::new(key, TEST_NETWORK_ID),
        now_ms,
    )
}

/// Apply a signed `Tombstone` retraction of `values` by the author of `live`'s first element (or
/// `fallback_seed` when empty) at `now_ms`, returning the resulting carrier with `Remove` proofs.
pub(crate) fn signed_tombstone_on(
    live: &Entry,
    values: &[&str],
    now_ms: u128,
    fallback_seed: u32,
) -> Result<Entry> {
    let key = live
        .crdt
        .dots
        .first()
        .and_then(|d| resolve_test_data_key(d.version.actor))
        .unwrap_or_else(|| test_data_key(fallback_seed));
    let actor = key.delegator_did();
    let raw = data_carrier(live.did, values, now_ms);
    let retract_version = raw.issue_version_after(now_ms, actor, live.hlc_versions().max())?;
    let tomb = EntryOperation::Tombstone(raw)
        .stamped(now_ms, actor)?
        .with_author_proofs_versioned(
            actor,
            MessageSigner::new(&key, TEST_NETWORK_ID),
            now_ms,
            Some(retract_version),
        )?;
    live.operate(now_ms, tomb, actor)
}

/// An entry with a retention bound one hour ahead, inside the admission maximum, so a fixture
/// that is written to storage or carried in a sync message passes storage admission.
pub(crate) fn live_entry(did: Did, data: Vec<Bytes>, kind: EntryKind) -> Entry {
    live(Entry::new(did, data, kind))
}

/// Stamp an existing fixture with a live retention bound, and give an undotted data fixture
/// element dots and cryptographic proofs issued now (with `operation = Did::default()` so
/// `has_write_witness()` stays `false` when re-stamped by an operation).
pub(crate) fn live(entry: Entry) -> Entry {
    with_retention(dotted_now(entry), get_epoch_ms() + FIXTURE_RETENTION_MS)
}

/// Give an undotted data fixture one dot and proof per element with `operation = Did::default()`
/// and `counter = 0`; a fixture that already carries dots, and every relay inbox, is unchanged.
fn dotted_now(mut entry: Entry) -> Entry {
    if entry.kind == EntryKind::Data
        && !entry.data.is_empty()
        && entry.crdt.dots.is_empty()
        && entry.crdt.register.is_none()
        && entry.crdt.tombstones.is_empty()
    {
        let now_ms = get_epoch_ms();
        let key = test_data_key(1);
        let version = EntryVersion::new(now_ms, key.delegator_did(), Did::default());
        entry.crdt.dots = (0..entry.data.len())
            .map(|index| EntryDot {
                version,
                index: u32::try_from(index).unwrap_or(u32::MAX),
            })
            .collect();
        if let Ok(signed) = sign_data_operation(EntryOperation::Extend(entry.clone()), &key, now_ms)
        {
            return signed.entry().clone();
        }
    }
    entry
}

/// Stamp an existing fixture with the retention bound `expires_at_ms`.
pub(crate) fn with_retention(mut entry: Entry, expires_at_ms: u128) -> Entry {
    entry.expires_at_ms = Some(expires_at_ms);
    entry
}

/// Stamp an existing fixture with a retention bound that has already elapsed.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn expired(entry: Entry) -> Entry {
    with_retention(entry, 1)
}

/// An undotted data carrier of `values` under `did`, live for an hour from `now_ms`: what a
/// writer issues an operation on before stamping it.
pub(crate) fn data_carrier(did: Did, values: &[&str], now_ms: u128) -> Entry {
    let data = values
        .iter()
        .map(|value| Bytes::copy_from_slice(value.as_bytes()))
        .collect();
    with_retention(
        Entry::new(did, data, EntryKind::Data),
        now_ms + FIXTURE_RETENTION_MS,
    )
}

/// `operation` of [`data_carrier`]`(did, values, now_ms)`, stamped and cryptographically signed by
/// `writer` (resolved via [`resolve_test_data_key`]) at `now_ms`.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn stamped_operation(
    operation: fn(Entry) -> EntryOperation,
    did: Did,
    values: &[&str],
    now_ms: u128,
    writer: Did,
) -> Result<EntryOperation> {
    match resolve_test_data_key(writer) {
        Some(key) => {
            let stamped = operation(data_carrier(did, values, now_ms))
                .stamped(now_ms, key.delegator_did())?;
            sign_data_operation(stamped, &key, now_ms)
        }
        None => operation(data_carrier(did, values, now_ms)).stamped(now_ms, writer),
    }
}

/// The delta [`stamped_operation`] carries: the shape a replica holds after that write.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn stamped_delta(
    operation: fn(Entry) -> EntryOperation,
    did: Did,
    values: &[&str],
    now_ms: u128,
    writer: Did,
) -> Result<Entry> {
    Ok(stamped_operation(operation, did, values, now_ms, writer)?
        .entry()
        .clone())
}

/// A removes-only data carrier of `count` removes of distinct values tagged `item_prefix`, issued
/// at `issued_at_ms`, live for an hour from now and signed with a Merkle retraction proof batch.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn removes_only_carrier(
    did: Did,
    count: usize,
    issued_at_ms: u128,
    item_prefix: &str,
) -> Result<Entry> {
    let key = test_data_key(1);
    let actor = key.delegator_did();
    let version = EntryVersion::new(issued_at_ms, actor, Did::from(2u32));
    let mut values = Vec::with_capacity(count);
    let mut dots = Vec::with_capacity(count);
    let mut tombstones = Vec::with_capacity(count);
    for index in 0..count {
        let idx_u32 = u32::try_from(index).map_err(|_| crate::error::Error::MessageSizeOverflow)?;
        let value = Bytes::from(format!("{item_prefix}-{index}"));
        let dot = EntryDot {
            version,
            index: idx_u32,
        };
        tombstones.push(crate::dht::entry::EntryTombstone::of(&value, dot));
        values.push(value);
        dots.push(dot);
    }
    let mut raw_retract = Entry::new(did, values, EntryKind::Data);
    raw_retract.crdt.dots = dots;
    let signed_retract =
        sign_data_operation(EntryOperation::Tombstone(raw_retract), &key, issued_at_ms)?;
    let proofs = signed_retract.entry().crdt.proofs.clone();
    let mut entry = with_retention(
        Entry::new(did, Vec::new(), EntryKind::Data),
        get_epoch_ms() + FIXTURE_RETENTION_MS,
    );
    entry.crdt.tombstones = tombstones;
    entry.crdt.proofs = proofs;
    Ok(entry)
}

/// A placement outside the affine replica set of `entry_key` under `redundancy`.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn non_affine_placement(entry_key: Did, redundancy: u16) -> Result<Did> {
    let placements = entry_key.rotate_affine(redundancy)?;
    for attempt in 0..512 {
        let candidate = Entry::gen_did(&format!("non-affine placement {attempt}"))?;
        if !placements.contains(&candidate) {
            return Ok(candidate);
        }
    }

    Err(crate::error::Error::InvalidMessage(
        "could not sample non-affine placement".to_string(),
    ))
}

/// An in-memory relay store: the named choice of a fixture whose relay carriers need not
/// survive its process. Production never builds one, since Law 1 of durable-records admits no
/// volatile relay store (#1021): a node without a retained one refuses custody instead.
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn volatile_relay_storage() -> crate::dht::EntryStorage {
    Box::new(crate::storage::MemStorage::new())
}

/// Relay replication with the default `r` and no age gate: the named choice of a fixture whose
/// nodes hold relay mail from their first moment, where production waits for the age gate
/// (`Law (Age gate)`, #777).
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn ungated_relay_replication() -> crate::dht::RelayReplication {
    crate::dht::RelayReplication {
        age_gate_ms: 0,
        ..crate::dht::RelayReplication::default()
    }
}

/// An in-memory replay store: the named choice of a fixture whose replay windows need not
/// survive its process. Production never builds one (#1022): a node without an authoritative
/// replay store refuses every replay transition instead.
pub(crate) fn volatile_replay_storage() -> crate::message::ReplayStorage {
    Box::new(crate::storage::MemStorage::<crate::message::ReplayRecord>::new())
}

/// A live inbox delta for `destination`: one custom message from a fresh sender, held now by
/// `holder` inside [`TEST_NETWORK_ID`].
#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub(crate) fn held_inbox_for(destination: Did, holder: &DelegateeKey) -> Result<Entry> {
    let sender = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let payload = MessagePayload::new_send(
        Message::custom(b"held")?,
        MessageSigner::new(&sender, TEST_NETWORK_ID),
        destination,
        destination,
    )?;
    let held = HeldMessage::hold(
        payload,
        MessageSigner::new(holder, TEST_NETWORK_ID),
        get_epoch_ms(),
    )?;
    Ok(live(Entry::inbox_delta(&held)?))
}

pub(crate) mod activity;

/// The payload frames one node's transport dispatched since this value was taken.
///
/// A test that asserts how many frames it sent counts them here, not with the thread's
/// `dummy_controlled::sent_count`. Every node of a test runs on the test's thread, so the
/// thread's count also holds what a peer sends in answer, such as a probe offer, a storage
/// report or a confirmation, whenever the peer's handler is polled before the assertion (#1034).
#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub(crate) struct DispatchedFrames<'a> {
    /// The node's transport.
    transport: &'a SwarmTransport,
    /// Its count when this value was taken.
    before: usize,
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
impl<'a> DispatchedFrames<'a> {
    /// Count the payload frames `transport` dispatches from now.
    pub(crate) fn from_now(transport: &'a SwarmTransport) -> Self {
        Self {
            transport,
            before: transport.dispatched_payload_frames_for_test(),
        }
    }

    /// The payload frames dispatched since [`Self::from_now`].
    pub(crate) fn count(&self) -> usize {
        self.transport.dispatched_payload_frames_for_test() - self.before
    }
}
#[cfg(all(feature = "wasm", target_family = "wasm"))]
pub mod wasm;

#[cfg(not(all(feature = "wasm", target_family = "wasm")))]
pub mod default;

#[allow(dead_code)]
pub fn setup_tracing() {
    let subscriber = tracing_subscriber::FmtSubscriber::builder()
        .with_max_level(tracing::Level::DEBUG)
        .finish();

    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");
}

pub async fn manually_establish_connection(swarm1: &Swarm, swarm2: &Swarm) {
    assert!(swarm1.transport.get_connection(swarm2.did()).is_none());
    assert!(swarm2.transport.get_connection(swarm1.did()).is_none());

    let offer = swarm1.create_offer(swarm2.did()).await.unwrap();
    let answer = swarm2
        .answer_offer(offer)
        .await
        .unwrap()
        .answer()
        .expect("swarm2 holds no offer of its own, so it answers");
    swarm1.accept_answer(answer).await.unwrap();
}

#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
pub fn ring_topology_converged(nodes: &[&Swarm]) -> Result<bool> {
    let members: Vec<Did> = nodes.iter().map(|node| node.did()).collect();
    for node in nodes {
        let expected_successor = topology::successors(&members, node.did(), 1)
            .into_iter()
            .next()
            .unwrap_or(node.did());
        let expected_predecessor = topology::predecessor(&members, node.did());
        let observed_predecessor = node.dht().topology_state()?.predecessor();
        if node.dht().successors().min()? != expected_successor
            || observed_predecessor != expected_predecessor
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn replace_observed_fingers(swarm: &Swarm, fingers: &[(usize, Did)]) -> Result<()> {
    swarm.dht().replace_fingers_for_test(fingers)
}

#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
pub(crate) fn midpoint_storage_key(local: Did, lower: Did, upper: Did) -> Did {
    let midpoint =
        (topology::dist(local, lower) + topology::dist(local, upper)) / BigUint::from(2_u8);
    local + Did::from(midpoint)
}

#[cfg(any(
    all(feature = "dummy", not(target_family = "wasm")),
    all(feature = "wasm", target_family = "wasm")
))]
pub(crate) fn tail_storage_key(local: Did, lower: Did) -> Did {
    let ring_size = BigUint::from(1_u8) << topology::RING_BITS;
    let midpoint = (topology::dist(local, lower) + ring_size) / BigUint::from(2_u8);
    local + Did::from(midpoint)
}

pub fn multi_frame_storage_sync_entries() -> Result<Vec<PlacedEntry>> {
    let topic = "shared multi-frame storage contention";
    let entry_did = Entry::gen_did(topic)?;
    let payload = Bytes::from(vec![0xcd; 1024 * 1024]);
    let entry = live_entry(entry_did, vec![payload], EntryKind::Data);
    Ok(vec![PlacedEntry::new(entry_did, entry)])
}

pub fn control_interleaves_transfer(
    trace: &[(MessageCategory, u64, usize)],
    data_class: MessageCategory,
) -> bool {
    trace.iter().enumerate().any(|(first_index, first)| {
        first.0 == data_class
            && trace
                .iter()
                .enumerate()
                .skip(first_index.saturating_add(1))
                .any(|(later_index, later)| {
                    later.0 == data_class
                        && later.1 == first.1
                        && later.2 > first.2
                        && trace[first_index.saturating_add(1)..later_index]
                            .iter()
                            .any(|event| event.0 == MessageCategory::DhtControl)
                })
    })
}

/// Frames of `category` admitted in `trace`.
#[cfg(any(
    all(feature = "std", not(feature = "dummy")),
    all(feature = "wasm", target_family = "wasm")
))]
pub fn frame_count(trace: &[(MessageCategory, u64, usize)], category: MessageCategory) -> usize {
    trace.iter().filter(|event| event.0 == category).count()
}

/// Whether a control round may send its next control: the `data_class` transfer moved on past
/// the control just sent, which is traced once `trace` holds more than `controls_before`
/// control frames.
///
/// ```text
/// progressed ≡ (#control(trace) > controls_before ∧ ∃ data frame after the last control)
///              ∨ interleaves(trace) ∨ transfers_in_flight = 0
/// ```
///
/// Position, not a count snapshot, decides the first disjunct, so a data frame admitted before
/// the control never satisfies it. The trace does not tell the test's controls from other
/// `DhtControl` traffic on the link: when the test's controls are the only such traffic, as in
/// the native fixture, consecutive controls always have a data frame between them; when other
/// control traffic shares the link, as in the browser soak's maintenance, the data frame follows
/// the latest control of any origin, which paces the rounds but no longer guarantees it.
/// The control's own activity cannot satisfy it either, and evaluating it only reads the trace,
/// so it sends nothing. The last disjunct ends the rounds once the transfer is done and nothing
/// more can interleave.
#[cfg(any(
    all(feature = "std", not(feature = "dummy")),
    all(feature = "wasm", target_family = "wasm")
))]
pub fn data_transfer_progressed(
    trace: &[(MessageCategory, u64, usize)],
    data_class: MessageCategory,
    controls_before: usize,
    transfers_in_flight: usize,
) -> bool {
    let data_follows_last_control = trace
        .iter()
        .rposition(|event| event.0 == MessageCategory::DhtControl)
        .is_some_and(|last_control| {
            trace
                .iter()
                .skip(last_control.saturating_add(1))
                .any(|event| event.0 == data_class)
        });
    (frame_count(trace, MessageCategory::DhtControl) > controls_before && data_follows_last_control)
        || control_interleaves_transfer(trace, data_class)
        || transfers_in_flight == 0
}

pub fn assert_control_interleaves_transfer(
    trace: &[(MessageCategory, u64, usize)],
    data_class: MessageCategory,
) {
    assert!(
        control_interleaves_transfer(trace, data_class),
        "control must run between frames of one data transfer: {trace:?}"
    );
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub fn byte_debug_fragment(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(8)
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn structured_log_fields<'line>(
    line: &'line str,
    event_marker: &str,
) -> Option<Vec<(&'line str, &'line str)>> {
    let (_, fields) = line.rsplit_once(event_marker)?;
    fields
        .split_ascii_whitespace()
        .map(|field| field.split_once('='))
        .collect()
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
fn field_occurs_once(fields: &[(&str, &str)], expected: (&str, &str)) -> bool {
    let mut matching = fields.iter().filter(|(key, _)| *key == expected.0);
    matches!(matching.next(), Some((_, value)) if *value == expected.1) && matching.next().is_none()
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub fn assert_single_structured_log_event(
    lines: &[&str],
    target: &str,
    event_message: &str,
    unique_field: (&str, &str),
    expected_fields: &[(&str, String)],
    forbidden_fragments: &[&str],
) -> std::result::Result<(), String> {
    let event_marker = format!(" {target}: {event_message} ");
    let matching = lines
        .iter()
        .filter(|line| line.contains(&event_marker))
        .copied()
        .collect::<Vec<_>>();
    let [event] = matching.as_slice() else {
        return Err(format!(
            "expected one `{target}: {event_message}` event, found {}",
            matching.len()
        ));
    };
    let Some(fields) = structured_log_fields(event, &event_marker) else {
        return Err(format!(
            "structured event fields could not be parsed: {event}"
        ));
    };
    if !field_occurs_once(&fields, unique_field) {
        return Err(format!(
            "structured event omitted unique `{}={}`: {event}",
            unique_field.0, unique_field.1
        ));
    }
    let expected_field_count = expected_fields.len().saturating_add(1);
    if fields.len() != expected_field_count {
        return Err(format!(
            "structured event contained {} fields, expected {expected_field_count}: {event}",
            fields.len()
        ));
    }
    for (expected_key, expected_value) in expected_fields {
        if !field_occurs_once(&fields, (*expected_key, expected_value.as_str())) {
            return Err(format!(
                "structured event omitted `{expected_key}={expected_value}`: {event}"
            ));
        }
    }
    for fragment in forbidden_fragments {
        if event.contains(fragment) {
            return Err(format!(
                "structured event contained forbidden `{fragment}`: {event}"
            ));
        }
        if let Some(leaking_line) = lines.iter().find(|line| line.contains(fragment)) {
            return Err(format!(
                "log scope contained forbidden `{fragment}`: {leaking_line}"
            ));
        }
    }
    Ok(())
}

#[cfg(all(feature = "dummy", not(target_family = "wasm")))]
pub fn outbound_capacity_released(transport: &SwarmTransport, peer: Did) -> bool {
    matches!(
        transport.outbound_admitted_transfer_count_for_test(peer),
        None | Some(0)
    )
}

#[cfg(all(test, feature = "dummy", not(target_family = "wasm")))]
mod test_structured_log_assertion;

/// Hex secrets of [`fixed_secret_keys`]; a request for `N` keys takes the first `N`.
const FIXED_SECRET_KEY_HEX: [&str; 4] = [
    "65860affb4b570dba06db294aa7c676f68e04a5bf2721243ad3cbc05a79c68c0",
    "1f9275dbafdfba81942eb3330b07f38cbee4ebb86bdc2174af9648d5f5509a54",
    "27b2fe8ceaf3a6a720f12658301351960b128672e9da4d6f4dead366af3fd834",
    "4a1c8e3f0b7d2965e8a13c57f09b4d26e7c1a85f3b0d9e624c7a18f5d03b6e92",
];

/// The first `N ≤ 4` fixed identities, in ascending address order, so fixtures that depend
/// on ring placement are the same on every run.
pub fn fixed_secret_keys<const N: usize>() -> Result<[SecretKey; N]> {
    let mut keys = FIXED_SECRET_KEY_HEX
        .iter()
        .take(N)
        .map(|hex| SecretKey::try_from(*hex).map_err(crate::error::Error::from))
        .collect::<Result<Vec<_>>>()?;
    keys.sort_by_key(|key| key.address());
    keys.try_into().map_err(|_| {
        crate::error::Error::InvalidMessage(format!("at most 4 fixed keys, {N} requested"))
    })
}
