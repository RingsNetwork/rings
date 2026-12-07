//! Laws of `Hop_i` (`circuit::hop`): paid, at most once, identity, and the client position.

use rings_core::dht::Did;

use super::super::admission::OnionAdmissionRejection;
use super::super::admission::OnionChargeRejection;
use super::super::hop::hop;
use super::super::hop::OnionHopDrop;
use super::super::hop::OnionHopOutcome;
use super::arguments;
use super::is_tag;
use super::Fixture;
use super::CLIENT;
use super::NOW_MS;
use crate::onion::circuit::OnionAdmissionLink;
use crate::onion::session::OnionSessionArguments;
use crate::onion::sphinx::cell::OnionCell;
use crate::onion::sphinx::cell::OnionStep;
use crate::onion::sphinx::class::OnionLoopClass;
use crate::onion::OnionServiceName;

/// A cell from a sender with no live link is refused before it is charged or peeled (Paid).
#[test]
fn test_a_cell_off_a_live_link_is_refused_unpeeled() {
    let mut fixture = Fixture::new();
    let built = fixture.build(1, b"value");

    assert!(matches!(
        fixture.hops[0].step(Did::from(7_u32), built.cell),
        OnionHopOutcome::Refused(OnionChargeRejection::LinkNotLive)
    ));
}

/// A cell of the right width whose header is noise is charged and dropped at the peel: cover
/// and garbage cost their sender the same as a real cell (Paid).
#[test]
fn test_noise_of_a_class_width_is_charged_then_dropped_at_the_peel() {
    let mut fixture = Fixture::new();
    let noise = OnionCell::parse(&vec![0x5a; OnionLoopClass::DEFAULT.cell_bytes()]).expect("width");

    assert!(matches!(
        fixture.hops[0].step(Did::from(CLIENT), noise),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(_))
    ));
    assert_eq!(
        fixture.hops[0].admission.sender_units(Did::from(CLIENT)),
        1,
        "charged u(b) exactly once"
    );
}

/// Paid, per class (#834 Tests): a class-`b` cell is charged `b / 16 KiB` units before its
/// header is read, and a refused one nothing.
#[test]
fn test_a_cell_is_charged_the_units_of_its_class() {
    let mut fixture = Fixture::new();
    let class = OnionLoopClass::MiB1;
    let noise = OnionCell::parse(&vec![0x5a; class.cell_bytes()]).expect("width");

    assert!(matches!(
        fixture.hops[0].step(Did::from(CLIENT), noise),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(_))
    ));
    assert_eq!(
        fixture.hops[0].admission.sender_units(Did::from(CLIENT)),
        class.units().get()
    );
    let refused = OnionCell::parse(&vec![0; OnionLoopClass::DEFAULT.cell_bytes()]).expect("width");
    assert!(matches!(
        fixture.hops[0].step(Did::from(7_u32), refused),
        OnionHopOutcome::Refused(_)
    ));
    assert_eq!(fixture.hops[0].admission.sender_units(Did::from(7_u32)), 0);
}

/// A layer is relayed once; the same cell again is its replay, charged and dropped (L9), and
/// the relayed cell keeps the received class and width (L1).
#[test]
fn test_a_relayed_layer_is_admitted_at_most_once_and_keeps_its_width() {
    let mut fixture = Fixture::new();
    let bytes = fixture.build(2, b"value").cell.into_bytes();
    let received = OnionCell::parse(&bytes).expect("width");
    let class = received.class();

    let OnionHopOutcome::Stepped(OnionStep::Relayed { next, cell }) =
        fixture.hops[0].step(Did::from(CLIENT), received)
    else {
        panic!("the guard relays");
    };
    assert_eq!(next, fixture.hops[1].did());
    assert_eq!(cell.class(), class);
    assert_eq!(cell.into_bytes().len(), bytes.len());
    assert!(matches!(
        fixture.hops[0].step(Did::from(CLIENT), OnionCell::parse(&bytes).expect("width")),
        OnionHopOutcome::Dropped(OnionHopDrop::Admission(OnionAdmissionRejection::Replayed))
    ));
}

/// A node that registers no `relay` drops a relay layer after admission (D1′).
#[test]
fn test_a_relay_layer_at_a_non_relay_is_dropped() {
    let mut fixture = Fixture::new();
    let built = fixture.build(3, b"value");
    let guard = &mut fixture.hops[0];

    assert!(matches!(
        hop(
            &mut guard.admission,
            std::slice::from_ref(&guard.kem_key),
            false,
            |_| false,
            Did::from(CLIENT),
            NOW_MS,
            built.cell,
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::NotRelay)
    ));
}

/// The loop reaches `h` as its application and the client's value, and the reply `h` produces
/// returns through `r₁₁, g` to the client, which recognises its tag without a peel (D6′).
#[test]
fn test_a_loop_runs_to_its_symbol_and_returns_to_the_client() {
    let mut fixture = Fixture::new();
    let built = fixture.build(4, b"client value");
    let cell = fixture.run_forward_segment(built.cell);
    let from = fixture.hops[1].did();

    let OnionHopOutcome::Stepped(OnionStep::Consumed {
        symbol,
        arguments: consumed,
        value,
        surb,
    }) = fixture.hops[2].step(from, cell)
    else {
        panic!("h consumes");
    };
    assert_eq!(symbol, OnionServiceName::tcp().into());
    assert_eq!(OnionSessionArguments::decode(&consumed), Some(arguments()));
    assert_eq!(value.as_slice(), b"client value");

    let (next, reply) = surb.produce(b"reply value").expect("produce the reply");
    assert_eq!(next, fixture.hops[3].did());
    let returned = fixture.run_return_segment(reply);
    assert_eq!(returned.loop_tag(), built.reply.tag);

    // The client, as a node, sees the cell arrive from its guard with a live tag: `Returned`,
    // even under a key that could not peel it.
    let mut client = super::Hop::new(0x63).linked(&[fixture.hops[0].did()]);
    let guard = fixture.hops[0].did();
    let OnionHopOutcome::Returned { tag, cell } = hop(
        &mut client.admission,
        std::slice::from_ref(&client.kem_key),
        true,
        is_tag(built.reply.tag),
        guard,
        NOW_MS,
        returned,
    ) else {
        panic!("the client's own tag returns");
    };
    assert_eq!(tag, built.reply.tag);
    assert_eq!(
        cell.open(&built.reply.key).expect("opens").as_slice(),
        b"reply value"
    );
}

/// Adjacency: a relay layer whose `next` is not a live link of the hop is dropped before replay
/// admission, so it neither makes the hop emit toward an unlinked peer nor burns the layer's
/// replay nonce before that link finishes opening (#895 H1, #1262).
#[test]
fn test_a_relay_layer_to_a_peer_with_no_link_is_dropped() {
    let mut fixture = Fixture::new();
    let built = fixture.build(5, b"value");
    let cell_bytes = built.cell.into_bytes();
    let r02 = fixture.hops[1].did();
    let guard = &mut fixture.hops[0];
    guard
        .admission
        .link_closed(NOW_MS, OnionAdmissionLink::new(r02, 0));

    assert!(matches!(
        guard.step(
            Did::from(CLIENT),
            OnionCell::parse(&cell_bytes).expect("width"),
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::NextNotLive)
    ));
    assert_eq!(
        guard.admission.sender_units(Did::from(CLIENT)),
        1,
        "Paid still charges u(b) on NextNotLive"
    );

    // Once the link to `next` opens, the unburned cell succeeds instead of failing Replayed.
    guard
        .admission
        .link_opened(NOW_MS, OnionAdmissionLink::new(r02, 1))
        .expect("reopen link");
    assert!(matches!(
        guard.step(
            Did::from(CLIENT),
            OnionCell::parse(&cell_bytes).expect("width"),
        ),
        OnionHopOutcome::Stepped(OnionStep::Relayed { next, .. }) if next == r02
    ));
}

/// In-process delegation + KEM renewal (#1153, #1223, #1404): a hop whose key ring holds
/// `[current, retained]` peels cells sealed to the retained pre-renewal KEM key as well as cells
/// sealed to `current`, and drops cells sealed to the pre-renewal key once it is no longer in the ring.
#[test]
fn test_hop_peels_cells_sealed_to_retained_pre_renewal_key() {
    let mut fixture = Fixture::new();
    let built_pre_renewal = fixture.build(6, b"pre-renewal");
    let pre_renewal_bytes = built_pre_renewal.cell.into_bytes();

    // Rotate guard's delegatee key (and bound KEM key) for the same account DID.
    let guard_secret = crate::onion::tests::fixture::fixture_secret(1);
    let renewed_key = rings_core::delegation::DelegateeKey::new_with_seckey_at(
        &guard_secret,
        600_000,
        NOW_MS + 1,
    )
    .expect("renewed guard delegation");
    assert_eq!(renewed_key.delegator_did(), fixture.hops[0].did());
    assert_ne!(
        renewed_key.delegatee_public_key(),
        fixture.hops[0].key.delegatee_public_key()
    );
    let renewed_kem_key = crate::onion::tests::fixture::fixture_kem_for_delegatee(&renewed_key);

    let _retained_delegatee = std::mem::replace(&mut fixture.hops[0].key, renewed_key);
    let retained_kem_key = std::mem::replace(&mut fixture.hops[0].kem_key, renewed_kem_key.clone());
    let built_post_renewal = fixture.build(7, b"post-renewal");

    // With only `current` (`[renewed_kem_key]`), the pre-renewal cell fails HMAC verification.
    assert!(matches!(
        hop(
            &mut fixture.hops[0].admission,
            std::slice::from_ref(&renewed_kem_key),
            true,
            |_| false,
            Did::from(CLIENT),
            NOW_MS,
            OnionCell::parse(&pre_renewal_bytes).expect("width"),
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(
            crate::onion::sphinx::header::OnionPeelError::Invalid
        ))
    ));

    // With `[renewed_kem_key, retained_kem_key]`, both pre-renewal and post-renewal cells peel and relay.
    let keys = [renewed_kem_key, retained_kem_key];
    let r02 = fixture.hops[1].did();
    let guard = &mut fixture.hops[0];
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            Did::from(CLIENT),
            NOW_MS,
            OnionCell::parse(&pre_renewal_bytes).expect("width"),
        ),
        OnionHopOutcome::Stepped(OnionStep::Relayed { next, .. }) if next == r02
    ));
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            Did::from(CLIENT),
            NOW_MS,
            built_post_renewal.cell,
        ),
        OnionHopOutcome::Stepped(OnionStep::Relayed { next, .. }) if next == r02
    ));
}

/// Multi-key rotation grace charging (#14): each hybrid KEM decapsulation attempt is charged
/// `u(b)` before it runs; random cover fails at the SEC1 curve-point check and pays once, while
/// a bad-MAC cell with a valid curve point or a cell matching the second key pays twice; if
/// remaining budget cannot cover the second attempt, the second key is not tried.
#[test]
fn test_hop_charges_per_decapsulation_attempt_during_rotation_grace() {
    let mut fixture = Fixture::new();
    let built_retired = fixture.build(8, b"retired-key-cell");
    let retired_bytes = built_retired.cell.into_bytes();

    // Rotate guard's KEM key, retaining the old one during grace.
    let guard_secret = crate::onion::tests::fixture::fixture_secret(1);
    let renewed_key = rings_core::delegation::DelegateeKey::new_with_seckey_at(
        &guard_secret,
        600_000,
        NOW_MS + 1,
    )
    .expect("renewed guard delegation");
    let renewed_kem_key = crate::onion::tests::fixture::fixture_kem_for_delegatee(&renewed_key);
    let _old_del = std::mem::replace(&mut fixture.hops[0].key, renewed_key);
    let retired_kem_key = std::mem::replace(&mut fixture.hops[0].kem_key, renewed_kem_key.clone());
    let built_current = fixture.build(9, b"current-key-cell");
    let current_bytes = built_current.cell.into_bytes();

    let keys = [renewed_kem_key, retired_kem_key];
    let guard = &mut fixture.hops[0];
    let client = Did::from(CLIENT);

    // 1. Valid cell for `keys[0]` (current): succeeds on attempt 1 -> charges 1 unit.
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            client,
            NOW_MS,
            OnionCell::parse(&current_bytes).expect("width"),
        ),
        OnionHopOutcome::Stepped(OnionStep::Relayed { .. })
    ));
    assert_eq!(guard.admission.sender_units(client), 1);

    // 2. Valid cell for `keys[1]` (retired): attempt 1 fails MAC, attempt 2 succeeds -> charges 2 units.
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            client,
            NOW_MS,
            OnionCell::parse(&retired_bytes).expect("width"),
        ),
        OnionHopOutcome::Stepped(OnionStep::Relayed { .. })
    ));
    assert_eq!(guard.admission.sender_units(client), 3);

    // 3. Bad-MAC cell with valid SEC1 point: tries both keys -> charges 2 units.
    let mut bad_mac = current_bytes.clone();
    let mac_idx = crate::onion::sphinx::header::ONION_HEADER_BYTES - 1;
    bad_mac[mac_idx] ^= 0xff;
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            client,
            NOW_MS,
            OnionCell::parse(&bad_mac).expect("width"),
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(
            crate::onion::sphinx::header::OnionPeelError::Invalid
        ))
    ));
    assert_eq!(guard.admission.sender_units(client), 5);

    // 4. Random cover with invalid SEC1 point (all-zero prefix): rejected before decap -> charges 1 unit.
    let cover = OnionCell::parse(&vec![0_u8; OnionLoopClass::DEFAULT.cell_bytes()]).expect("width");
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            client,
            NOW_MS,
            cover,
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(
            crate::onion::sphinx::header::OnionPeelError::Invalid
        ))
    ));
    assert_eq!(guard.admission.sender_units(client), 6);

    // 5. When remaining sender budget is exactly 1 unit, a cell for `keys[1]` pays 1 for attempt 1
    //    and is dropped without attempting `keys[1]`.
    let cap = crate::onion::circuit::ONION_ADMISSION_SENDER_UNITS;
    let remaining_to_leave_one = cap - guard.admission.sender_units(client) - 1;
    let link = guard.admission.live_link(client).expect("live link");
    for _ in 0..remaining_to_leave_one {
        let _ = guard
            .admission
            .charge_peel_attempt(NOW_MS, link, OnionLoopClass::DEFAULT);
    }
    assert_eq!(guard.admission.sender_units(client), cap - 1);
    assert!(matches!(
        hop(
            &mut guard.admission,
            &keys,
            true,
            |_| false,
            client,
            NOW_MS,
            OnionCell::parse(&retired_bytes).expect("width"),
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(
            crate::onion::sphinx::header::OnionPeelError::Invalid
        ))
    ));
    assert_eq!(
        guard.admission.sender_units(client),
        cap,
        "only the first attempt was charged; second attempt was refused before decapsulation"
    );
}

/// End-to-end loop traversal across guard KEM rotation: a loop built before rotation traverses
/// the full forward segment, exit consumption, and return segment through `hop()` during grace
/// with `[renewed, retained]` (and `[retained, renewed]`), and fails once the retired key is evicted.
#[test]
fn test_end_to_end_loop_succeeds_across_guard_rotation_and_fails_after_eviction() {
    let mut fixture = Fixture::new();
    let built_pre = fixture.build(10, b"pre-rotation payload");
    let pre_bytes = built_pre.cell.into_bytes();

    // Rotate guard's KEM key; keep the retired key for grace.
    let guard_secret = crate::onion::tests::fixture::fixture_secret(1);
    let renewed_key = rings_core::delegation::DelegateeKey::new_with_seckey_at(
        &guard_secret,
        600_000,
        NOW_MS + 1,
    )
    .expect("renewed guard delegation");
    let renewed_kem_key = crate::onion::tests::fixture::fixture_kem_for_delegatee(&renewed_key);
    let _old_del = std::mem::replace(&mut fixture.hops[0].key, renewed_key);
    let retired_kem_key = std::mem::replace(&mut fixture.hops[0].kem_key, renewed_kem_key.clone());

    let grace_keys = [renewed_kem_key.clone(), retired_kem_key.clone()];
    let r02 = fixture.hops[1].did();

    // Forward hop 0 (guard) peels pre-rotation cell during grace.
    let OnionHopOutcome::Stepped(OnionStep::Relayed { next, cell }) = hop(
        &mut fixture.hops[0].admission,
        &grace_keys,
        true,
        |_| false,
        Did::from(CLIENT),
        NOW_MS,
        OnionCell::parse(&pre_bytes).expect("width"),
    ) else {
        panic!("guard relays pre-rotation cell during grace");
    };
    assert_eq!(next, r02);

    // Forward hop 1 -> exit hop 2 -> produce reply.
    let OnionHopOutcome::Stepped(OnionStep::Relayed { cell, .. }) =
        fixture.hops[1].step(fixture.hops[0].did(), cell)
    else {
        panic!("r02 relays");
    };
    let OnionHopOutcome::Stepped(OnionStep::Consumed { value, surb, .. }) =
        fixture.hops[2].step(r02, cell)
    else {
        panic!("exit consumes");
    };
    assert_eq!(value.as_slice(), b"pre-rotation payload");

    let (_, reply) = surb.produce(b"pre-rotation reply").expect("produce reply");
    let OnionHopOutcome::Stepped(OnionStep::Relayed { cell, .. }) =
        fixture.hops[3].step(fixture.hops[2].did(), reply)
    else {
        panic!("r11 relays reply");
    };
    // Return hop through guard using `[retained, renewed]` reversed order also succeeds!
    let reversed_grace_keys = [retired_kem_key, renewed_kem_key.clone()];
    let r11 = fixture.hops[3].did();
    let OnionHopOutcome::Stepped(OnionStep::Relayed { next, cell }) = hop(
        &mut fixture.hops[0].admission,
        &reversed_grace_keys,
        true,
        |_| false,
        r11,
        NOW_MS,
        cell,
    ) else {
        panic!("guard relays pre-rotation return cell during grace");
    };
    assert_eq!(next, Did::from(CLIENT));
    assert_eq!(cell.loop_tag(), built_pre.reply.tag);
    assert_eq!(
        cell.open(&built_pre.reply.key).expect("opens").as_slice(),
        b"pre-rotation reply"
    );

    // After eviction (`[renewed_kem_key]` only), a fresh pre-rotation cell is dropped at peel.
    let mut fixture2 = Fixture::new();
    let built_evicted = fixture2.build(11, b"after-eviction");
    assert!(matches!(
        hop(
            &mut fixture2.hops[0].admission,
            std::slice::from_ref(&renewed_kem_key),
            true,
            |_| false,
            Did::from(CLIENT),
            NOW_MS,
            built_evicted.cell,
        ),
        OnionHopOutcome::Dropped(OnionHopDrop::Peel(
            crate::onion::sphinx::header::OnionPeelError::Invalid
        ))
    ));
}
