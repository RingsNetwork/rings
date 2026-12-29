//! Pure state-machine and fault-schedule law tests for [`super`] (`#1381`, Round-2 hardening).

use super::*;
use crate::dht::reconcile::NonEmptyAscItems;

fn synthetic_item(idx: u32) -> ReconcileItem {
    let mut h = [0_u8; 20];
    h[16..20].copy_from_slice(&idx.to_be_bytes());
    let did = Did::from(ethereum_types::H160::from(h));
    let mut digest = [0_u8; 32];
    digest[0..4].copy_from_slice(&idx.to_le_bytes());
    digest[31] = 0xa5;
    ReconcileItem::new(did, did, digest)
}

fn synthetic_versioned_item(idx: u32, version: u8) -> ReconcileItem {
    let mut item = synthetic_item(idx);
    item.digest[30] = version;
    item
}

fn pure_receiver_step_with_pin(
    sessions: &mut ReconcileSessions,
    peer: Did,
    pinned: bool,
    local_items: &[ReconcileItem],
    sketch: &EntryReconcileSketch,
    now_ms: u128,
) -> Result<Option<EntryReconcileRequest>> {
    let key = (peer, sketch.scope);
    let resume_after = sessions.fallback_cursor(&key);
    let plan = match precheck_sketch(sessions, &key, sketch, (resume_after, None), now_ms)? {
        SketchPrecheck::Settled { session, reply } => {
            sessions.apply(key, pinned, session);
            return Ok(reply);
        }
        SketchPrecheck::ResumeCachedSymbols {
            decoder,
            start_index,
        } => {
            let ReconcilePayload::Symbols { symbols, .. } = &sketch.payload else {
                return Ok(None);
            };
            evaluate_symbol_round(
                decoder,
                start_index,
                symbols,
                sketch.fingerprint,
                (resume_after, None),
                now_ms,
            )
        }
        SketchPrecheck::NeedsLocalItems {
            fallback_pages_remaining,
        } => match &sketch.payload {
            ReconcilePayload::Fallback(page) => {
                let pages_remaining = fallback_pages_remaining.unwrap_or(0);
                let Some(plan) = evaluate_fallback_page(
                    local_items.to_vec(),
                    sketch.fingerprint,
                    page,
                    pages_remaining,
                    now_ms,
                ) else {
                    sessions.apply(key, pinned, SessionEffect::Remove);
                    return Ok(None);
                };
                plan
            }
            ReconcilePayload::Symbols {
                start_index,
                symbols,
            } => {
                let decoder = Box::new(RibltDecoder::from_local_items(local_items.to_vec()));
                if decoder.local_fingerprint() == sketch.fingerprint {
                    sessions.apply(key, pinned, SessionEffect::Remove);
                    return Ok(None);
                }
                evaluate_symbol_round(
                    decoder,
                    *start_index,
                    symbols,
                    sketch.fingerprint,
                    (resume_after, None),
                    now_ms,
                )
            }
        },
    };
    sessions.apply(key, pinned, plan.session);
    let local_by_key: BTreeMap<Did, ReconcileItem> =
        local_items.iter().map(|it| (it.key, *it)).collect();
    let wanted: Vec<Did> = plan
        .candidates
        .iter()
        .filter(|candidate| match local_by_key.get(&candidate.key) {
            None => true,
            Some(held) => {
                held.entry_did == candidate.entry_did
                    && held != *candidate
                    && !sessions.is_dominated_digest(
                        peer,
                        candidate.key,
                        candidate.digest,
                        held.digest,
                    )
            }
        })
        .take(crate::dht::reconcile::MAX_RECONCILE_WANTED_KEYS)
        .map(|it| it.key)
        .collect();
    Ok(build_request_if_needed(
        sketch.scope,
        sketch.fingerprint,
        WantedKeys::try_from_vec(wanted)?,
        plan.continuation,
    ))
}

fn pure_receiver_step(
    sessions: &mut ReconcileSessions,
    peer: Did,
    local_items: &[ReconcileItem],
    sketch: &EntryReconcileSketch,
    now_ms: u128,
) -> Result<Option<EntryReconcileRequest>> {
    pure_receiver_step_with_pin(sessions, peer, true, local_items, sketch, now_ms)
}

/// Law (No Non-Terminal Absorbing Stutter & Bounded Idle Expiration):
/// Across every reachable non-terminal frontier (`4, 20, 80, 208`) and timestamp offset,
/// `precheck_sketch` on `start_index == 0` **never** returns `(SessionEffect::Unchanged, None)`:
/// - For `dt < RECONCILE_SESSION_IDLE_TTL_MS`, it preserves the frontier (`Unchanged`) and
///   re-emits `Some(MoreSymbols { next_index: frontier, .. })`.
/// - For `dt >= RECONCILE_SESSION_IDLE_TTL_MS`, it expires the cached decoder (`NeedsLocalItems`).
#[test]
fn law_active_session_never_stutters_silently_on_round_zero_offer() -> Result<()> {
    let sender_items: Vec<ReconcileItem> = (1..=220).map(synthetic_item).collect();
    let local_items: Vec<ReconcileItem> = (1..=10).map(synthetic_item).collect();
    let peer = synthetic_item(999).key;
    let scope = ReconcileScope::AffineStorage;
    let key = (peer, scope);
    let t0 = 1_700_000_000_000_u128;
    let sketch_0 = build_initial_reconcile_sketch(scope, sender_items.clone())
        .expect("non-empty round-0 sketch");

    let mut sessions = ReconcileSessions::default();
    let mut cur_sketch = sketch_0.clone();
    let mut visited_frontiers = Vec::new();
    while let Some(req) = pure_receiver_step(&mut sessions, peer, &local_items, &cur_sketch, t0)? {
        let ReconcileContinuation::MoreSymbols { next_index, .. } = req.continuation else {
            break;
        };
        visited_frontiers.push(next_index);
        for dt in [0_u128, 1_000, 30_000, RECONCILE_SESSION_IDLE_TTL_MS - 1] {
            match precheck_sketch(&sessions, &key, &sketch_0, (None, None), t0 + dt)? {
                SketchPrecheck::Settled {
                    session: SessionEffect::Unchanged,
                    reply: Some(retry_req),
                } => {
                    assert!(
                        matches!(
                            retry_req.continuation,
                            ReconcileContinuation::MoreSymbols { next_index: idx, .. }
                                if idx == next_index
                        ),
                        "frontier {next_index} regressed on retry: {:?}",
                        retry_req.continuation
                    );
                }
                _ => panic!("active frontier {next_index} at dt={dt} produced illegal transition"),
            }
        }
        for dt in [
            RECONCILE_SESSION_IDLE_TTL_MS,
            RECONCILE_SESSION_IDLE_TTL_MS + 5_000,
        ] {
            assert!(matches!(
                precheck_sketch(&sessions, &key, &sketch_0, (None, None), t0 + dt)?,
                SketchPrecheck::NeedsLocalItems {
                    fallback_pages_remaining: None
                }
            ));
        }
        cur_sketch = build_continuation_sketch(
            scope,
            req.target_fingerprint,
            req.continuation,
            sender_items.clone(),
        )
        .expect("continuation sketch");
    }
    assert_eq!(visited_frontiers, vec![4, 20, 80, 208]);
    Ok(())
}

#[derive(Clone, Copy)]
enum FaultSchedule {
    DropRequest(usize),
    DropContinuation(usize),
    DuplicateOfferBefore(usize),
}

fn verify_fault_schedule_converges(
    peer: Did,
    local_base: &[ReconcileItem],
    sender_items: &[ReconcileItem],
    expected_missing: &BTreeSet<Did>,
    sketch_0: &EntryReconcileSketch,
    fault: FaultSchedule,
) -> Result<()> {
    let scope = ReconcileScope::AffineStorage;
    let mut sessions = ReconcileSessions::default();
    let mut local_now = local_base.to_vec();
    let mut collected = BTreeSet::new();
    let mut now_ms = 1_700_000_000_000_u128;
    let mut inbound_queue = VecDeque::from([sketch_0.clone()]);
    let mut round_idx = 0_usize;
    let mut periodic_ticks = 0_usize;

    while &collected != expected_missing {
        if inbound_queue.is_empty() {
            periodic_ticks += 1;
            assert!(periodic_ticks <= 8, "liveness violation: schedule stalled!");
            now_ms += 15_000;
            inbound_queue.push_back(sketch_0.clone());
        }
        let inbound = inbound_queue.pop_front().expect("non-empty queue");
        if matches!(fault, FaultSchedule::DuplicateOfferBefore(r) if r == round_idx) {
            if let Some(dup_req) =
                pure_receiver_step(&mut sessions, peer, &local_now, sketch_0, now_ms)?
            {
                if let Some(dup_cont) = build_continuation_sketch(
                    scope,
                    dup_req.target_fingerprint,
                    dup_req.continuation,
                    sender_items.to_vec(),
                ) {
                    inbound_queue.push_back(dup_cont);
                }
            }
        }
        let req_opt = pure_receiver_step(&mut sessions, peer, &local_now, &inbound, now_ms)?;
        let current_round = round_idx;
        round_idx += 1;
        let Some(req) = req_opt else {
            continue;
        };
        if matches!(fault, FaultSchedule::DropRequest(r) if r == current_round) {
            continue;
        }
        for &wanted_key in &req.wanted_keys {
            if let Some(found) = sender_items.iter().find(|it| it.key == wanted_key) {
                collected.insert(wanted_key);
                local_now.push(*found);
            }
        }
        local_now = unique_items_by_key(local_now);
        if let Some(cont_sketch) = build_continuation_sketch(
            scope,
            req.target_fingerprint,
            req.continuation,
            sender_items.to_vec(),
        ) {
            if !matches!(fault, FaultSchedule::DropContinuation(r) if r == round_idx) {
                inbound_queue.push_back(cont_sketch);
            }
        }
    }
    assert!(
        sessions.entries.is_empty(),
        "converged schedule must leave zero cached sessions"
    );
    Ok(())
}

/// Law (Bounded-Step Liveness under Arbitrary Single-Packet Loss & Duplicate Round-0 Races):
/// Exhaustively injects request drops, continuation drops, and concurrent duplicate round-0
/// offers across every round `r in 0..=5` for both multi-round RIBLT (`|Δ| = 48`) and
/// RIBLT-to-Fallback crossover (`|Δ| = 280`), proving every schedule converges to exact `A \ B`
/// in bounded steps with zero leaked sessions.
#[test]
fn law_lossy_and_reordered_schedules_converge_in_bounded_steps() -> Result<()> {
    let peer = synthetic_item(999).key;
    let scope = ReconcileScope::AffineStorage;
    for delta_len in [48_u32, 280_u32] {
        let local_base: Vec<ReconcileItem> = (1..=8).map(synthetic_item).collect();
        let sender_items: Vec<ReconcileItem> = (1..=(8 + delta_len)).map(synthetic_item).collect();
        let expected_missing: BTreeSet<Did> = (9..=(8 + delta_len))
            .map(|i| synthetic_item(i).key)
            .collect();
        let sketch_0 =
            build_initial_reconcile_sketch(scope, sender_items.clone()).expect("round-0 sketch");
        for r in 0..=5 {
            verify_fault_schedule_converges(
                peer,
                &local_base,
                &sender_items,
                &expected_missing,
                &sketch_0,
                FaultSchedule::DropRequest(r),
            )?;
            if r >= 1 {
                verify_fault_schedule_converges(
                    peer,
                    &local_base,
                    &sender_items,
                    &expected_missing,
                    &sketch_0,
                    FaultSchedule::DropContinuation(r),
                )?;
                verify_fault_schedule_converges(
                    peer,
                    &local_base,
                    &sender_items,
                    &expected_missing,
                    &sketch_0,
                    FaultSchedule::DuplicateOfferBefore(r),
                )?;
            }
        }
    }
    Ok(())
}

/// Law (Stateful Monotonic Fallback & Ping-Pong Immunity — R2-03):
/// 1. Unsolicited `FallbackPage::More` without an active session settles in `O(1)` (`Settled { reply: None }`)
///    without touching storage I/O.
/// 2. Non-advancing `FallbackPage::More([item_1])` repeated after an active session settles in `O(1)`
///    with `reply: None` on the second frame.
/// 3. Strictly advancing 1-item `FallbackPage::More` frames terminate deterministically at
///    `MAX_RECONCILE_FALLBACK_PAGES` (`64`).
#[test]
fn law_unsolicited_or_non_advancing_fallback_pages_terminate_without_storage_io() -> Result<()> {
    let peer = synthetic_item(777).key;
    let scope = ReconcileScope::AffineStorage;
    let key = (peer, scope);
    let now_ms = 1_700_000_000_000_u128;
    let local_items = vec![synthetic_item(1)];
    let remote_fp = SetFingerprint::of_items((1..=100).map(synthetic_item));

    let one_item_more = |idx: u32| -> EntryReconcileSketch {
        let asc = NonEmptyAscItems::try_from_vec(vec![synthetic_item(idx)]).expect("1 item");
        EntryReconcileSketch {
            scope,
            fingerprint: remote_fp,
            payload: ReconcilePayload::Fallback(FallbackPage::More(asc)),
        }
    };

    // 1. Unsolicited Fallback with no session -> Settled(None), zero DB reads.
    let mut sessions = ReconcileSessions::default();
    assert!(matches!(
        precheck_sketch(&sessions, &key, &one_item_more(2), (None, None), now_ms)?,
        SketchPrecheck::Settled {
            session: SessionEffect::Unchanged,
            reply: None
        }
    ));

    // 2. Open a session via round-0 offer, then inject non-advancing `More([item_2])` twice.
    let sketch_0 = build_initial_reconcile_sketch(scope, (1..=100).map(synthetic_item))
        .expect("round-0 sketch");
    let _ = pure_receiver_step(&mut sessions, peer, &local_items, &sketch_0, now_ms)?;
    let first_reply =
        pure_receiver_step(&mut sessions, peer, &local_items, &one_item_more(2), now_ms)?;
    assert!(first_reply.is_some());
    // Repeating `one_item_more(2)` or regressing `one_item_more(1)` settles with `None` before DB read!
    for stale_idx in [1_u32, 2_u32] {
        assert!(matches!(
            precheck_sketch(
                &sessions,
                &key,
                &one_item_more(stale_idx),
                (None, None),
                now_ms
            )?,
            SketchPrecheck::Settled {
                session: SessionEffect::Unchanged,
                reply: None
            }
        ));
    }
    // A wrapped page from a CHANGED remote snapshot (shrunk below cursor 2: `last_key <= 2`)
    // MUST be accepted even when `pages_remaining < MAX_RECONCILE_FALLBACK_PAGES`.
    let shrunk_fp = SetFingerprint::of_items([synthetic_item(1)]);
    let wrapped_changed = EntryReconcileSketch {
        scope,
        fingerprint: shrunk_fp,
        payload: ReconcilePayload::Fallback(FallbackPage::More(
            NonEmptyAscItems::try_from_vec(vec![synthetic_item(1)]).expect("non-empty"),
        )),
    };
    assert!(matches!(
        precheck_sketch(&sessions, &key, &wrapped_changed, (None, None), now_ms)?,
        SketchPrecheck::NeedsLocalItems {
            fallback_pages_remaining: Some(63)
        }
    ));
    // An overlapping reordered page from a changed snapshot (`first_key = 1 <= 2 < last_key = 3`)
    // CANNOT be a legitimate wraparound and MUST be rejected.
    let overlap_fp = SetFingerprint::of_items([synthetic_item(1), synthetic_item(3)]);
    let overlapping_changed = EntryReconcileSketch {
        scope,
        fingerprint: overlap_fp,
        payload: ReconcilePayload::Fallback(FallbackPage::More(
            NonEmptyAscItems::try_from_vec(vec![synthetic_item(1), synthetic_item(3)])
                .expect("non-empty"),
        )),
    };
    assert!(matches!(
        precheck_sketch(&sessions, &key, &overlapping_changed, (None, None), now_ms)?,
        SketchPrecheck::Settled {
            session: SessionEffect::Unchanged,
            reply: None
        }
    ));
    // A changed-snapshot `More` page ending AT cursor 2 (`last_key == 2`) CANNOT be a legitimate
    // wraparound (since `More` guarantees a key > 2), whereas `Last` ending at 2 is valid.
    let at_cursor_fp = SetFingerprint::of_items([synthetic_item(1), synthetic_item(2)]);
    let more_ending_at_cursor = EntryReconcileSketch {
        scope,
        fingerprint: at_cursor_fp,
        payload: ReconcilePayload::Fallback(FallbackPage::More(
            NonEmptyAscItems::try_from_vec(vec![synthetic_item(1), synthetic_item(2)])
                .expect("non-empty"),
        )),
    };
    assert!(matches!(
        precheck_sketch(
            &sessions,
            &key,
            &more_ending_at_cursor,
            (None, None),
            now_ms
        )?,
        SketchPrecheck::Settled {
            session: SessionEffect::Unchanged,
            reply: None
        }
    ));
    let last_ending_at_cursor = EntryReconcileSketch {
        scope,
        fingerprint: at_cursor_fp,
        payload: ReconcilePayload::Fallback(FallbackPage::Last(
            NonEmptyAscItems::try_from_vec(vec![synthetic_item(1), synthetic_item(2)])
                .expect("non-empty"),
        )),
    };
    assert!(matches!(
        precheck_sketch(
            &sessions,
            &key,
            &last_ending_at_cursor,
            (None, None),
            now_ms
        )?,
        SketchPrecheck::NeedsLocalItems {
            fallback_pages_remaining: Some(63)
        }
    ));

    // 3. Strictly advancing 1-item `More` pages terminate at `MAX_RECONCILE_FALLBACK_PAGES`.
    let mut accepted_pages = 1_u32;
    for idx in 3..=200_u32 {
        match pure_receiver_step(
            &mut sessions,
            peer,
            &local_items,
            &one_item_more(idx),
            now_ms,
        )? {
            Some(req) => {
                accepted_pages += 1;
                if matches!(req.continuation, ReconcileContinuation::Complete) {
                    break;
                }
            }
            None => break,
        }
    }
    assert_eq!(accepted_pages, u32::from(MAX_RECONCILE_FALLBACK_PAGES));
    assert!(sessions.entries.is_empty());
    Ok(())
}

/// Law (Topology Session Isolation — R2-03):
/// Unreferenced inbound connections (`pinned == false`) are capped at
/// `MAX_UNREFERENCED_RECONCILE_SESSIONS` (`8`) and can **never** evict any `pinned == true`
/// topology or relay-chain neighbor session, even under 128 Sybil offers.
#[test]
fn law_unpinned_sybils_never_evict_pinned_neighbor_sessions() -> Result<()> {
    let scope = ReconcileScope::AffineStorage;
    let now_ms = 1_700_000_000_000_u128;
    let local_items = vec![synthetic_item(1)];
    let sketch_0 = build_initial_reconcile_sketch(scope, (1..=40).map(synthetic_item))
        .expect("round-0 sketch");
    let mut sessions = ReconcileSessions::default();

    // Insert 56 pinned neighbor sessions.
    let pinned_peers: Vec<Did> = (1000..1056).map(|i| synthetic_item(i).key).collect();
    for &peer in &pinned_peers {
        let _ = pure_receiver_step_with_pin(
            &mut sessions,
            peer,
            true,
            &local_items,
            &sketch_0,
            now_ms,
        )?;
    }

    // Flood 128 unpinned Sybil sessions.
    for i in 2000..2128 {
        let sybil = synthetic_item(i).key;
        let _ = pure_receiver_step_with_pin(
            &mut sessions,
            sybil,
            false,
            &local_items,
            &sketch_0,
            now_ms,
        )?;
    }

    for &peer in &pinned_peers {
        assert!(
            sessions.entries.contains_key(&(peer, scope)),
            "pinned neighbor session {peer} was evicted by unpinned Sybils"
        );
    }
    let unpinned_count = sessions.entries.values().filter(|s| !s.pinned).count();
    assert!(unpinned_count <= MAX_UNREFERENCED_RECONCILE_SESSIONS);
    Ok(())
}

/// Law (Semilattice Dominance Convergence — R2-02):
/// When receiver B holds strictly newer CRDT state `v2 > v1` while asymmetric sender A keeps
/// offering `v1`, B pulls `key` at most **once**, witnesses `v2.join(v1) == v2`, and suppresses
/// all subsequent pulls of `(A, key, v1)` until A mutates to a genuinely new `v3`.
#[test]
fn law_semilattice_dominated_digests_converge_in_one_pull_without_storm() -> Result<()> {
    let peer_a = synthetic_item(500).key;
    let scope = ReconcileScope::AffineStorage;
    let now_ms = 1_700_000_000_000_u128;
    let item_a_v1 = synthetic_versioned_item(10, 1);
    let item_b_v2 = synthetic_versioned_item(10, 2);
    let local_b = vec![item_b_v2];
    let sketch_a_v1 =
        build_initial_reconcile_sketch(scope, [item_a_v1]).expect("non-empty v1 sketch");

    let mut sessions = ReconcileSessions::default();
    // Pass 1: B pulls key 10 once, joins `v2.join(v1) == v2`, and records dominance.
    let req_1 = pure_receiver_step(&mut sessions, peer_a, &local_b, &sketch_a_v1, now_ms)?
        .expect("first offer pulls divergent key once");
    assert_eq!(req_1.wanted_keys.as_slice(), &[item_a_v1.key]);
    sessions.record_dominated_digest(peer_a, item_a_v1.key, item_a_v1.digest, item_b_v2.digest);

    // Passes 2..5: A still holds stale `v1`; B emits ZERO requests!
    for tick in 1..=4_u128 {
        assert!(
            pure_receiver_step(
                &mut sessions,
                peer_a,
                &local_b,
                &sketch_a_v1,
                now_ms + tick * 15_000
            )?
            .is_none(),
            "stale dominated offer triggered a redundant pull storm on tick {tick}"
        );
    }

    // Pass 6: A mutates key 10 to `v3 != v1`; B immediately pulls `v3`!
    let item_a_v3 = synthetic_versioned_item(10, 3);
    let sketch_a_v3 =
        build_initial_reconcile_sketch(scope, [item_a_v3]).expect("non-empty v3 sketch");
    let req_v3 = pure_receiver_step(
        &mut sessions,
        peer_a,
        &local_b,
        &sketch_a_v3,
        now_ms + 90_000,
    )?
    .expect("genuinely new remote digest v3 must be pulled");
    assert_eq!(req_v3.wanted_keys.as_slice(), &[item_a_v3.key]);
    Ok(())
}

/// Law (Bounded-Session Fallback Progress Without Tail Starvation):
/// When two peers share a large prefix exceeding `64` fallback pages (`32_768` items) and differ
/// on `300` tail keys (`> 256` symbol budget), exhausting the first 64-page fallback session
/// saves `fallback_cursor` so the next periodic offer resumes immediately past the matching
/// prefix and repairs the entire missing tail without rescanning `0..32_768`.
#[test]
fn law_fallback_pagination_preserves_cursor_across_bounded_sessions_until_tail_converges(
) -> Result<()> {
    let peer = synthetic_item(999_999).key;
    let scope = ReconcileScope::AffineStorage;
    let shared_prefix_len = (usize::from(MAX_RECONCILE_FALLBACK_PAGES)
        * crate::dht::reconcile::MAX_RECONCILE_FALLBACK_ITEMS) as u32;
    let tail_delta = 300_u32;
    let mut local_now: Vec<ReconcileItem> = (1..=shared_prefix_len).map(synthetic_item).collect();
    let sender_items: Vec<ReconcileItem> = (1..=(shared_prefix_len + tail_delta))
        .map(synthetic_item)
        .collect();
    let expected_missing: BTreeSet<Did> = ((shared_prefix_len + 1)
        ..=(shared_prefix_len + tail_delta))
        .map(|i| synthetic_item(i).key)
        .collect();
    let sketch_0 =
        build_initial_reconcile_sketch(scope, sender_items.clone()).expect("round-0 sketch");

    let mut sessions = ReconcileSessions::default();
    let mut collected = BTreeSet::new();
    let mut now_ms = 1_700_000_000_000_u128;

    // Periodic offer #1: peels 256 symbols -> falls back from `after: None` -> scans 64 matching
    // pages -> terminates session while saving `fallback_cursor = key(32_768)`.
    let mut cur = Some(sketch_0.clone());
    while let Some(inbound) = cur.take() {
        if let Some(req) = pure_receiver_step(&mut sessions, peer, &local_now, &inbound, now_ms)? {
            for &w in &req.wanted_keys {
                collected.insert(w);
            }
            cur = build_continuation_sketch(
                scope,
                req.target_fingerprint,
                req.continuation,
                sender_items.clone(),
            );
        }
    }
    assert!(collected.is_empty());
    assert_eq!(
        sessions.fallback_cursor(&(peer, scope)),
        Some(synthetic_item(shared_prefix_len).key)
    );

    // Interrupted resumption: if the resumed FallbackItems request/reply is dropped and the active
    // session expires after `RECONCILE_SESSION_IDLE_TTL_MS`, the checkpoint is still preserved!
    now_ms += 15_000;
    let mut dropped_cur = Some(sketch_0.clone());
    while let Some(inbound) = dropped_cur.take() {
        if let Some(req) = pure_receiver_step(&mut sessions, peer, &local_now, &inbound, now_ms)? {
            if matches!(req.continuation, ReconcileContinuation::FallbackItems { after } if after.is_some())
            {
                // Drop the fallback response!
                break;
            }
            dropped_cur = build_continuation_sketch(
                scope,
                req.target_fingerprint,
                req.continuation,
                sender_items.clone(),
            );
        }
    }
    now_ms += RECONCILE_SESSION_IDLE_TTL_MS + 1_000;
    assert_eq!(
        sessions.fallback_cursor(&(peer, scope)),
        Some(synthetic_item(shared_prefix_len).key)
    );

    // Periodic offer #2 (after interruption): resumes fallback directly at `after: Some(key(32_768))`
    // and recovers all 300 missing tail keys in one page (`FallbackPage::Last`), clearing `fallback_cursor`!
    let mut cur = Some(sketch_0);
    while let Some(inbound) = cur.take() {
        if let Some(req) = pure_receiver_step(&mut sessions, peer, &local_now, &inbound, now_ms)? {
            for &w in &req.wanted_keys {
                if let Some(found) = sender_items.iter().find(|it| it.key == w) {
                    collected.insert(w);
                    local_now.push(*found);
                }
            }
            local_now = unique_items_by_key(local_now);
            cur = build_continuation_sketch(
                scope,
                req.target_fingerprint,
                req.continuation,
                sender_items.clone(),
            );
        }
    }
    assert_eq!(collected, expected_missing);
    assert_eq!(sessions.fallback_cursor(&(peer, scope)), None);

    // Regression: if a 64-page scan saves `cursor = key(32_768)` and the sender then expires the
    // entire suffix `> key(32_768)` while mutating `300` prefix keys (`1..=300`), the next offer
    // consumes and wraps the stale cursor immediately, repairing all `300` prefix keys in one round!
    sessions.apply((peer, scope), true, SessionEffect::ExhaustedFallback {
        next_after: synthetic_item(shared_prefix_len).key,
    });
    let mut shrunk_sender = local_now.clone();
    for (idx, slot) in shrunk_sender.iter_mut().enumerate().take(300) {
        *slot = synthetic_versioned_item((idx + 1) as u32, 9);
    }
    shrunk_sender.truncate(shared_prefix_len as usize);
    let shrunk_sketch =
        build_initial_reconcile_sketch(scope, shrunk_sender.clone()).expect("shrunk round-0");
    let mut repaired_prefix = BTreeSet::new();
    now_ms += 15_000;
    let mut cur = Some(shrunk_sketch);
    while let Some(inbound) = cur.take() {
        if let Some(req) = pure_receiver_step(&mut sessions, peer, &local_now, &inbound, now_ms)? {
            for &w in &req.wanted_keys {
                repaired_prefix.insert(w);
            }
            cur = build_continuation_sketch(
                scope,
                req.target_fingerprint,
                req.continuation,
                shrunk_sender.clone(),
            );
        }
    }
    assert_eq!(repaired_prefix.len(), 300);
    assert_eq!(sessions.fallback_cursor(&(peer, scope)), None);
    Ok(())
}
