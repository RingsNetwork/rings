//! Wire fixtures and laws of the message model.
use bytes::Bytes;

use super::*;
use crate::delegation::DelegateeKey;
use crate::dht::entry::Entry;
use crate::dht::entry::EntryKind;
use crate::dht::entry::EntryOperation;
use crate::dht::entry::PlacedEntry;
use crate::dht::entry::PlacedEntryOperation;
use crate::dht::entry::PlacementMiss;
use crate::dht::entry::SyncedEntryAck;
use crate::dht::PreviousHolder;
use crate::dht::StorageSyncPurpose;
use crate::ecc::SecretKey;

pub(super) struct MessageFixture {
    did: Did,
    entry: Entry,
}

/// The instant the fixture's session was delegated.
const FIXTURE_DELEGATED_AT_MS: u128 = 1_700_000_000_000;
/// The lifetime of the fixture's session.
const FIXTURE_SESSION_TTL_MS: u64 = 86_400_000;

/// The fixture session of the account key `account` over the delegatee key `delegatee`, both
/// the scalar of their 64-digit hex form.
fn fixture_session(account: &str, delegatee: &str) -> Result<DelegateeKey> {
    Ok(DelegateeKey::from_test_keys(
        &SecretKey::try_from(account)?,
        SecretKey::try_from(delegatee)?,
        FIXTURE_DELEGATED_AT_MS,
        FIXTURE_SESSION_TTL_MS,
    )?)
}

impl MessageFixture {
    /// The fixture: fixed keys, so every body but the parts a signature stamps with the clock
    /// is the same in every run; under a simulation runtime's clock, all of it is (the wire
    /// golden vectors, #1107).
    pub(super) fn new() -> Result<Self> {
        let provider = fixture_session(
            "0000000000000000000000000000000000000000000000000000000000000001",
            "0000000000000000000000000000000000000000000000000000000000000002",
        )?;
        let did = provider.delegator_did();
        Ok(Self {
            did,
            entry: Entry::new(did, Vec::new(), EntryKind::Data),
        })
    }
}

pub(super) trait SampleMessageBody: Sized {
    fn sample(fixture: &MessageFixture) -> Result<Self>;
}

pub(super) fn sample_body<T: SampleMessageBody>(fixture: &MessageFixture) -> Result<T> {
    T::sample(fixture)
}

impl<T> SampleMessageBody for Box<T>
where T: SampleMessageBody
{
    fn sample(fixture: &MessageFixture) -> Result<Self> {
        T::sample(fixture).map(Box::new)
    }
}

macro_rules! sample_message_body {
    ($body:ty, |$fixture:ident| $sample:expr) => {
        impl SampleMessageBody for $body {
            fn sample($fixture: &MessageFixture) -> Result<Self> {
                Ok($sample)
            }
        }
    };
}

sample_message_body!(ConnectNode, |_fixture| ConnectNode::initial_offer(
    Bytes::new(),
    DhtProtocolMode::new(1, 1, 1),
    crate::dht::RelayCustody::Holds,
    ConnectNode::test_kem_offer(),
));
sample_message_body!(FindSuccessorSend, |fixture| FindSuccessorSend {
    did: fixture.did,
    strict: false,
    then: FindSuccessorReportHandler::None,
});
sample_message_body!(FindSuccessorReport, |fixture| FindSuccessorReport {
    did: fixture.did,
    handler: FindSuccessorReportHandler::None,
});
sample_message_body!(NotifyPredecessorSend, |fixture| NotifyPredecessorSend {
    did: fixture.did,
});
sample_message_body!(Leave, |fixture| Leave {
    successor_list: vec![fixture.did],
});
sample_message_body!(EntryQuery, |fixture| EntryQuery::affine(
    fixture.did,
    fixture.did,
    1,
));
sample_message_body!(EntryQueryReport, |fixture| EntryQueryReport::Affine(
    FoundEntry {
        data: Some(fixture.entry.clone()),
        misses: vec![PlacementMiss::new(fixture.did, fixture.did)],
        resource: fixture.did,
        redundancy: 1,
    }
));
sample_message_body!(EntryMutate, |fixture| EntryMutate::Placed(
    PlacedEntryOperation {
        placement: fixture.did,
        op: EntryOperation::Overwrite(fixture.entry.clone()),
        report: true,
    }
));
sample_message_body!(EntryMutateReport, |fixture| EntryMutateReport::Affine {
    operation: OperationDigest::of(&EntryOperation::Extend(fixture.entry.clone()))?,
    placement: fixture.did,
    outcome: StoreOutcome::Stored,
});
sample_message_body!(EntrySync, |fixture| {
    EntrySync::Push(EntrySyncPush {
        purpose: StorageSyncPurpose::AdditiveRepair,
        destination: StorageSyncDestination::physical_owner(fixture.did),
        data: vec![PlacedEntry::new(fixture.did, fixture.entry.clone())],
    })
});
sample_message_body!(EntrySyncReport, |fixture| {
    EntrySyncReport::Persisted(EntrySyncAck::new(
        StorageSyncPurpose::AdditiveRepair,
        StorageSyncDestination::physical_owner(fixture.did),
        fixture.did,
        vec![SyncedEntryAck::new(fixture.did, fixture.entry.clone())],
    ))
});
sample_message_body!(RelayCustodyRoute, |fixture| {
    RelayCustodyRoute::AnnouncePrevious(vec![PreviousHolder {
        holder: fixture.did,
        run_start: fixture.did,
    }])
});
sample_message_body!(AppMessage, |fixture| AppMessage::new(
    ProtocolId::ECHO,
    Bytes::from(fixture.did.to_string().into_bytes()),
));
sample_message_body!(QueryForTopoInfoSend, |fixture| QueryForTopoInfoSend {
    did: fixture.did,
    then: QueryFor::Stabilization,
    request_id: uuid::Uuid::nil(),
});
sample_message_body!(QueryForTopoInfoReport, |fixture| QueryForTopoInfoReport {
    info: TopoInfo {
        successors: vec![fixture.did],
        predecessor: Some(fixture.did),
        predecessors: vec![fixture.did],
        relay_custody: crate::dht::RelayCustody::Holds,
    },
    then: QueryFor::Stabilization,
    request_id: uuid::Uuid::nil(),
});

fn random_did() -> Did {
    SecretKey::random().address().into()
}

#[test]
fn test_find_successor_send_predicate_names_local_report_rule() {
    let local = random_did();
    let remote = random_did();
    let then = FindSuccessorReportHandler::None;

    let strict_local = FindSuccessorSend {
        did: local,
        strict: true,
        then: then.clone(),
    };
    assert!(strict_local.accepts_local_successor(local));

    let strict_remote = FindSuccessorSend {
        did: remote,
        strict: true,
        then: then.clone(),
    };
    assert!(!strict_remote.accepts_local_successor(local));

    let relaxed_remote = FindSuccessorSend {
        did: remote,
        strict: false,
        then,
    };
    assert!(relaxed_remote.accepts_local_successor(local));
}

#[test]
fn test_find_successor_report_predicate_names_remote_successor() {
    let local = random_did();
    let remote = random_did();
    let request_id = uuid::Uuid::from_u128(19);

    let local_report = FindSuccessorReport {
        did: local,
        handler: FindSuccessorReportHandler::Connect { request_id },
    };
    assert!(!local_report.reports_remote_successor(local));

    let remote_report = FindSuccessorReport {
        did: remote,
        handler: FindSuccessorReportHandler::Connect { request_id },
    };
    assert!(remote_report.reports_remote_successor(local));
}

/// Proves that the connect report handler preserves its correlation token across wire
/// serialization.
#[test]
fn test_connect_report_handler_round_trips_its_correlation_token() -> Result<()> {
    let request_id = uuid::Uuid::from_u128(99);
    let handler = FindSuccessorReportHandler::Connect { request_id };
    let wire = rings_codec::serialize(&handler).map_err(crate::error::Error::CodecSerialize)?;
    let decoded: FindSuccessorReportHandler =
        rings_codec::deserialize(&wire).map_err(crate::error::Error::CodecDeserialize)?;

    match decoded {
        FindSuccessorReportHandler::Connect {
            request_id: decoded,
        } => {
            assert_eq!(decoded, request_id);
        }
        _ => {
            return Err(crate::error::Error::InvalidMessage(
                "connect correlation token changed variant on wire round trip".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Proves that the finger report handler preserves both components of its
/// correlation token across wire serialization.
///
/// The decoded variant must remain `FixFingerTable`, and its lower slot and
/// UUID must equal the original request exactly; otherwise a report could
/// escape the convergence state machine's ownership checks.
#[test]
fn test_finger_fix_report_handler_round_trips_its_correlation_token() -> Result<()> {
    let request = crate::dht::FingerFixRequest::new(17, uuid::Uuid::from_u128(42))
        .ok_or_else(|| crate::error::Error::InvalidMessage("invalid test request".to_owned()))?;
    let handler = FindSuccessorReportHandler::FixFingerTable { request };
    let wire = rings_codec::serialize(&handler).map_err(crate::error::Error::CodecSerialize)?;
    let decoded: FindSuccessorReportHandler =
        rings_codec::deserialize(&wire).map_err(crate::error::Error::CodecDeserialize)?;

    match decoded {
        FindSuccessorReportHandler::FixFingerTable { request: decoded } => {
            assert_eq!(decoded, request);
        }
        _ => {
            return Err(crate::error::Error::InvalidMessage(
                "finger correlation token changed variant on wire round trip".to_owned(),
            ));
        }
    }
    Ok(())
}

#[test]
fn test_topo_info_query_predicate_names_target_node() {
    let local = random_did();
    let remote = random_did();

    assert!(QueryForTopoInfoSend::new_for_sync(local).targets(local));
    assert!(!QueryForTopoInfoSend::new_for_sync(remote).targets(local));
}

#[test]
fn test_message_metadata_wire_indices_follow_enum_declaration_order() -> Result<()> {
    let messages = Message::test_variants()?;
    assert_eq!(messages.len(), MessageKind::WIRE_ORDER.len());
    for (position, ((wire_index, kind), message)) in
        MessageKind::WIRE_ORDER.iter().zip(messages).enumerate()
    {
        assert_eq!(usize::try_from(*wire_index), Ok(position));
        assert_eq!(message.kind(), *kind);
        assert_eq!(
            kind.requires_storage_route(),
            message.storage_sync_destination().is_some()
        );
    }
    Ok(())
}

/// The embedded [`DhtProtocolMode`] encodes as its flattened fields and [`ConnectStep`] enforces
/// canonical 1-byte single-round headers and 19-byte validated continuation headers (`|Rep| == |Spec|`).
#[test]
fn test_connect_step_canonical_bijection_and_decode_tightness() -> Result<()> {
    #[derive(Serialize)]
    struct Flattened {
        step: ConnectStep,
        handshake: Bytes,
        network_id: u32,
        storage_redundancy: u16,
        dht_virtual_nodes: u16,
        relay_custody: crate::dht::RelayCustody,
        link_kem: ConnectLinkKem,
    }

    let cont = ConnectStep::continuation(2, true, [7u8; 16])?;
    let flattened = Flattened {
        step: cont,
        handshake: Bytes::from_static(b"hs-payload"),
        network_id: 7,
        storage_redundancy: 3,
        dht_virtual_nodes: 160,
        relay_custody: crate::dht::RelayCustody::HoldsNone,
        link_kem: ConnectLinkKem::None,
    };
    let node = ConnectNode::try_new(
        cont,
        Bytes::from_static(b"hs-payload"),
        DhtProtocolMode::new(7, 3, 160),
        crate::dht::RelayCustody::HoldsNone,
        ConnectLinkKem::None,
    )?;
    assert_eq!(
        rings_codec::serialize(&node).map_err(Error::CodecSerialize)?,
        rings_codec::serialize(&flattened).map_err(Error::CodecSerialize)?,
    );

    for (step, expected_index, expected_final, expected_init) in [
        (ConnectStep::InitialOffer, 0, false, true),
        (ConnectStep::OneStepOffer, 0, true, true),
        (ConnectStep::FinalAnswer, 1, true, false),
    ] {
        let wire = rings_codec::serialize(&step).map_err(Error::CodecSerialize)?;
        assert_eq!(
            wire.len(),
            1,
            "single-round ConnectStep must encode in 1 byte"
        );
        assert_eq!(step.step_index(), expected_index);
        assert_eq!(step.is_final(), expected_final);
        assert_eq!(step.is_initiator_step(), expected_init);
        assert_eq!(step.session_id(), None);
        let decoded: ConnectStep =
            rings_codec::deserialize(&wire).map_err(Error::CodecDeserialize)?;
        assert_eq!(decoded, step);
    }

    let valid_wire = rings_codec::serialize(&cont).map_err(Error::CodecSerialize)?;
    assert_eq!(valid_wire.len(), 19);
    assert_eq!(
        rings_codec::deserialize::<ConnectStep>(&valid_wire).map_err(Error::CodecDeserialize)?,
        cont
    );

    #[derive(Serialize)]
    enum ForgedConnectStep {
        _InitialOffer,
        _OneStepOffer,
        _FinalAnswer,
        Continuation {
            step_index: u8,
            final_step: bool,
            session_id: [u8; 16],
        },
    }

    use rings_transport::core::transport::MAX_HANDSHAKE_STEPS;

    for (bad_index, bad_final) in [
        (0, false),
        (0, true),
        (1, true),
        (MAX_HANDSHAKE_STEPS - 1, false),
        (MAX_HANDSHAKE_STEPS, true),
        (255, true),
    ] {
        assert!(
            ConnectStep::continuation(bad_index, bad_final, [1u8; 16]).is_err(),
            "constructor must reject ({bad_index}, {bad_final})"
        );
        let forged = rings_codec::serialize(&ForgedConnectStep::Continuation {
            step_index: bad_index,
            final_step: bad_final,
            session_id: [1u8; 16],
        })
        .map_err(Error::CodecSerialize)?;
        assert!(
            rings_codec::deserialize::<ConnectStep>(&forged).is_err(),
            "deserializer must reject forged Continuation ({bad_index}, {bad_final})"
        );
    }
    Ok(())
}

/// Canonical bijection law for [`ProtocolId`]:
/// 1. Builtin names map to `ProtocolId::Builtin`, custom names `1..=128` bytes map to
///    `ProtocolId::Named`, and empty or `> 128` byte names are rejected.
/// 2. Forged wire bytes encoding `Named("e2e")`, `Named("")`, or `Named("x" * 129)` are rejected
///    by `Deserialize` so every valid protocol has a unique wire representation (`|Rep| == |Spec|`).
#[test]
fn test_protocol_id_canonical_bijection_and_decode_tightness() -> Result<()> {
    for (name, expected) in [
        ("onion-circuit", ProtocolId::ONION_CIRCUIT),
        ("tcp", ProtocolId::TCP),
        ("udp", ProtocolId::UDP),
        ("e2e", ProtocolId::E2E),
        ("echo", ProtocolId::ECHO),
        (
            "custom-js",
            ProtocolId::Named(super::CustomProtocolName::new("custom-js")?),
        ),
    ] {
        let parsed = ProtocolId::from_namespace(name)?;
        assert_eq!(parsed, expected);
        assert_eq!(parsed.namespace(), Some(name));
        let wire = rings_codec::serialize(&parsed).map_err(Error::CodecSerialize)?;
        let decoded: ProtocolId =
            rings_codec::deserialize(&wire).map_err(Error::CodecDeserialize)?;
        assert_eq!(decoded, parsed);
    }
    assert_eq!(ProtocolId::Raw.namespace(), None);
    assert!(ProtocolId::from_namespace("").is_err());
    assert!(ProtocolId::from_namespace(&"a".repeat(MAX_PROTOCOL_NAMESPACE_LEN + 1)).is_err());

    #[derive(Serialize)]
    enum ForgedProtocolId<'a> {
        Raw,
        Builtin(BuiltinProtocol),
        Named(&'a str),
    }
    let _ = (
        ForgedProtocolId::Raw,
        ForgedProtocolId::Builtin(BuiltinProtocol::Echo),
    );
    for invalid in [
        "",
        "onion-circuit",
        "tcp",
        "udp",
        "e2e",
        "echo",
        &"z".repeat(MAX_PROTOCOL_NAMESPACE_LEN + 1),
    ] {
        let forged = rings_codec::serialize(&ForgedProtocolId::Named(invalid))
            .map_err(Error::CodecSerialize)?;
        assert!(
            rings_codec::deserialize::<ProtocolId>(&forged).is_err(),
            "forged Named({invalid:?}) must be rejected"
        );
    }
    Ok(())
}

/// Proves that `EntryQuery`, `EntryMutate`, `EntrySync`, and `RelayCustodyRoute` refine
/// `MessageKind` pre-filters (`permits_destination_reset` and `requires_storage_route`) without
/// widening carrier destination reset or storage-route permits across sub-variants.
#[test]
fn test_unified_storage_and_relay_subvariants_preserve_routing_laws() -> Result<()> {
    let fixture = MessageFixture::new()?;
    let did = fixture.did;
    let relay_entry = Entry::new(did, Vec::new(), EntryKind::RelayMessage);
    let digest = OperationDigest::of(&EntryOperation::Extend(fixture.entry.clone()))?;

    let reset_cases = [
        (Message::EntryQuery(EntryQuery::affine(did, did, 1)), true),
        (Message::EntryQuery(EntryQuery::RelayInbox), false),
        (
            Message::EntryMutate(EntryMutate::Placed(PlacedEntryOperation {
                placement: did,
                op: EntryOperation::Overwrite(fixture.entry.clone()),
                report: false,
            })),
            true,
        ),
        (
            Message::EntryMutate(EntryMutate::Placed(PlacedEntryOperation {
                placement: did,
                op: EntryOperation::Extend(relay_entry),
                report: false,
            })),
            false,
        ),
        (
            Message::EntryMutate(EntryMutate::RelayReplica { digest, hold: None }),
            false,
        ),
        (
            Message::RelayCustodyRoute(RelayCustodyRoute::FindHolder {
                key: did,
                request_id: uuid::Uuid::nil(),
                excluded: Vec::new(),
            }),
            true,
        ),
        (
            Message::RelayCustodyRoute(RelayCustodyRoute::Declare(crate::dht::RelayCustody::Holds)),
            false,
        ),
        (
            Message::RelayCustodyRoute(RelayCustodyRoute::AnnouncePrevious(Vec::new())),
            false,
        ),
        (
            Message::RelayCustodyRoute(RelayCustodyRoute::HolderFound {
                key: did,
                request_id: uuid::Uuid::nil(),
                holder: None,
                horizon: None,
            }),
            false,
        ),
    ];
    for (msg, expected_reset) in reset_cases {
        assert!(msg.kind().permits_destination_reset());
        assert_eq!(msg.permits_destination_reset(), expected_reset, "{msg:?}");
    }

    let dest = StorageSyncDestination::physical_owner(did);
    let push = Message::EntrySync(EntrySync::Push(EntrySyncPush {
        purpose: StorageSyncPurpose::OwnershipHandoff,
        destination: dest,
        data: Vec::new(),
    }));
    let offer = Message::EntrySync(EntrySync::ReconcileSketch(EntryReconcileSketch {
        scope: ReconcileScope::RelayChain,
        fingerprint: crate::algebra::SetFingerprint::default(),
        payload: ReconcilePayload::Symbols {
            start_index: 0,
            symbols: SymbolWindow::try_from_vec(vec![crate::algebra::CodedSymbol::default()])?,
        },
    }));
    assert!(push.kind().requires_storage_route());
    assert_eq!(push.storage_sync_destination(), Some(dest));
    assert!(offer.kind().requires_storage_route());
    assert_eq!(offer.storage_sync_destination(), None);
    Ok(())
}
