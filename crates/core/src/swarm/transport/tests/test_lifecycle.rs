use std::collections::BTreeSet;

#[cfg(feature = "dummy")]
#[cfg(feature = "dummy")]
use super::super::delivery::SendCompletionOutcome;
use super::*;
#[cfg(feature = "dummy")]
use crate::dht::StorageSyncDestination;
#[cfg(feature = "dummy")]
use crate::dht::TopoInfo;

#[cfg(feature = "dummy")]
/// Build a transport whose peer is active, connected, and data-channel ready.
async fn transport_with_routable_peer(
) -> Result<(Arc<SwarmTransport>, Did, PendingConnectionAttempt)> {
    let transport = default_transport()?;
    let peer = SecretKey::random().address().into();
    let callback = SwarmTransportCallback::new(Arc::clone(&transport));
    let (attempt, _offer) = transport
        .prepare_connection_offer_with_attempt(peer, callback)
        .await?;
    transport.install_synthetic_link_keys_for_test(attempt, peer)?;
    assert!(transport.activate_connection_for_test(attempt)?);
    transport.force_connection_state_without_callback(peer, TransportConnectionState::Connected)?;
    transport.force_peer_channel_open_without_callback(peer, Some(true))?;
    Ok((transport, peer, attempt))
}

#[cfg(feature = "dummy")]
/// Join handle with a timeout-backed result channel for lock-contention tests.
struct BoundedThread<T> {
    /// Receives the worker result without blocking indefinitely on thread join.
    completion: std::sync::mpsc::Receiver<T>,
    /// Worker that is joined only after the bounded result is received.
    thread: std::thread::JoinHandle<()>,
}

#[cfg(feature = "dummy")]
impl<T: Send + 'static> BoundedThread<T> {
    fn spawn(operation: impl FnOnce() -> T + Send + 'static) -> Self {
        let (completion_tx, completion) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = operation();
            let _ = completion_tx.send(result);
        });
        Self { completion, thread }
    }

    fn finish(self, label: &'static str) -> Result<T> {
        let result = self
            .completion
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|error| Error::InvalidMessage(format!("{label} did not finish: {error}")))?;
        self.thread
            .join()
            .map_err(|_| Error::InvalidMessage(format!("{label} thread panicked")))?;
        Ok(result)
    }
}

#[cfg(feature = "dummy")]
/// Test handle for a deliberately held lifecycle critical section.
struct LifecycleGateController {
    /// Fires after the observed operation enters the lifecycle gate.
    entered: std::sync::mpsc::Receiver<()>,
    /// Releases the held operation so a contending retirement can proceed.
    release: std::sync::mpsc::SyncSender<()>,
}

#[cfg(feature = "dummy")]
impl LifecycleGateController {
    fn wait_until_entered(&self) -> Result<()> {
        self.entered
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|error| {
                Error::InvalidMessage(format!(
                    "lifecycle operation did not hold the gate: {error}"
                ))
            })
    }

    fn release(self) -> Result<()> {
        self.release.send(()).map_err(|error| {
            Error::InvalidMessage(format!("lifecycle gate release failed: {error}"))
        })
    }
}

#[cfg(feature = "dummy")]
/// Create an observer that proves an operation holds the lifecycle gate until released.
fn lifecycle_test_gate() -> (impl FnOnce() + Send + 'static, LifecycleGateController) {
    let (entered_tx, entered) = std::sync::mpsc::sync_channel(0);
    let (release, release_rx) = std::sync::mpsc::sync_channel(0);
    let hold = move || {
        entered_tx
            .send(())
            .expect("lifecycle gate observer must remain open");
        release_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("lifecycle gate must be released within the test bound");
    };
    (hold, LifecycleGateController { entered, release })
}

#[cfg(feature = "dummy")]
/// Retirement worker that must block behind another lifecycle operation.
struct BlockedRetirement {
    /// Notifies the test when retirement is waiting on the lifecycle gate.
    waiter_registered: std::sync::mpsc::Receiver<()>,
    /// Worker running the retirement operation under test.
    worker: BoundedThread<Result<Option<()>>>,
}

#[cfg(feature = "dummy")]
impl BlockedRetirement {
    fn spawn(transport: Arc<SwarmTransport>, peer: Did, attempt: PendingConnectionAttempt) -> Self {
        let (waiter_tx, waiter_registered) = std::sync::mpsc::sync_channel(0);
        let action_transport = Arc::clone(&transport);
        let worker = BoundedThread::spawn(move || {
            transport.retire_active_connection_with_observer_for_test(
                attempt,
                || {
                    let _ = waiter_tx.send(());
                },
                |_| {
                    action_transport.dht.remove(peer)?;
                    Ok(())
                },
            )
        });
        Self {
            waiter_registered,
            worker,
        }
    }

    fn wait_until_registered(&self, transport: &SwarmTransport) -> Result<()> {
        self.waiter_registered
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|error| {
                Error::InvalidMessage(format!("retirement waiter was not registered: {error}"))
            })?;
        if transport.retirement_waiter_count_for_test() != 1 {
            return Err(Error::InvalidMessage(
                "retirement waiter count did not witness lifecycle contention".to_string(),
            ));
        }
        Ok(())
    }

    fn finish(self) -> Result<Option<()>> {
        self.worker.finish("generation retirement")?
    }
}

#[test]
fn test_connection_lifecycle_registry_is_bounded_and_rejects_duplicate_peers() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(2, 8));
    let now = 1_000;
    let peer_a = SecretKey::random().address().into();
    let peer_b = SecretKey::random().address().into();
    let peer_c = SecretKey::random().address().into();

    let attempt_a = registry.reserve(peer_a, now)?;
    assert!(matches!(
        registry.reserve(peer_a, now),
        Err(Error::AlreadyConnected)
    ));
    let _attempt_b = registry.reserve(peer_b, now)?;
    assert!(matches!(
        registry.reserve(peer_c, now),
        Err(Error::PendingConnectionCapacityExceeded { capacity: 2 })
    ));
    assert_eq!(registry.pending_len(), 2);

    assert!(registry.remove_pending(attempt_a));
    assert_eq!(registry.pending_len(), 1);
    assert!(registry.reserve(peer_c, now).is_ok());
    Ok(())
}

#[test]
fn test_connection_lifecycle_registry_bounds_records_across_every_phase() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(2, 2));
    let now = 1_000;
    let peer_a = SecretKey::random().address().into();
    let peer_b = SecretKey::random().address().into();
    let peer_c = SecretKey::random().address().into();

    let attempt_a = registry.reserve(peer_a, now)?;
    assert!(registry.begin_admission(attempt_a));
    let admitting = registry
        .admitting_connection(attempt_a)
        .ok_or(Error::AlreadyConnected)?;
    admitting.activate();
    let _attempt_b = registry.reserve(peer_b, now)?;
    assert_eq!(
        registry.reservation_verdict(peer_c),
        ReservationVerdict::CapacityExceeded
    );
    assert!(registry.reservation_verdict(peer_c).needs_eviction());
    assert_eq!(
        registry.reservation_verdict(peer_a),
        ReservationVerdict::AlreadyConnected
    );
    assert!(matches!(
        registry.reserve(peer_c, now),
        Err(Error::ConnectionCapacityExceeded { capacity: 2 })
    ));
    assert_eq!(registry.pending_len(), 1);

    assert!(registry.remove_active(attempt_a));
    assert_eq!(
        registry.reservation_verdict(peer_c),
        ReservationVerdict::Admissible
    );
    assert!(registry.reserve(peer_c, now).is_ok());
    // Two pending records saturate both bounds; the handshake bound is the
    // verdict because it is decided before the total.
    assert_eq!(
        registry.reservation_verdict(peer_a),
        ReservationVerdict::PendingCapacityExceeded
    );
    assert!(registry.reserve(peer_a, now).is_err());
    Ok(())
}

/// The close law of the registry (#1098): closing returns every peer it holds a record of, in
/// any phase, and from then on it refuses every reservation, before any other verdict.
#[test]
fn test_a_closed_registry_returns_its_peers_and_refuses_every_reservation() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(2, 2));
    let now = 1_000;
    let admitted = SecretKey::random().address().into();
    let pending = SecretKey::random().address().into();
    let newcomer = SecretKey::random().address().into();
    let attempt = registry.reserve(admitted, now)?;
    assert!(registry.begin_admission(attempt));
    registry
        .admitting_connection(attempt)
        .ok_or(Error::AlreadyConnected)?
        .activate();
    let _pending = registry.reserve(pending, now)?;

    assert_eq!(registry.close(), BTreeSet::from([admitted, pending]));
    for peer in [admitted, pending, newcomer] {
        assert_eq!(
            registry.reservation_verdict(peer),
            ReservationVerdict::Closed
        );
        assert!(matches!(
            registry.reserve(peer, now),
            Err(Error::SwarmClosed)
        ));
    }
    assert!(registry.remove_active(attempt));
    assert_eq!(registry.close(), BTreeSet::from([pending]));
    Ok(())
}

/// A saturated handshake set is refused before the total bound is consulted,
/// so it never asks for an eviction.
#[test]
fn test_pending_saturation_is_not_a_capacity_verdict() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 3));
    let now = 1_000;
    let peer_a = SecretKey::random().address().into();
    let peer_b = SecretKey::random().address().into();

    let _attempt_a = registry.reserve(peer_a, now)?;
    let verdict = registry.reservation_verdict(peer_b);

    assert_eq!(verdict, ReservationVerdict::PendingCapacityExceeded);
    assert!(!verdict.needs_eviction());
    assert!(matches!(
        registry.reserve(peer_b, now),
        Err(Error::PendingConnectionCapacityExceeded { capacity: 1 })
    ));
    Ok(())
}

/// Law: the handshake share never exceeds the total.
#[test]
fn test_lifecycle_bounds_clamp_the_handshake_share_into_the_total() {
    let bounds = LifecycleBounds::new(8, 2);
    assert_eq!(bounds.pending(), 2);
    assert_eq!(bounds.total(), 2);
    assert_eq!(LifecycleBounds::new(2, 8).pending(), 2);
}

#[test]
fn test_stale_pending_callback_cannot_remove_a_replacement_attempt() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 8));
    let now = 1_000;
    let peer = SecretKey::random().address().into();

    let old_attempt = registry.reserve(peer, now)?;
    assert!(registry.remove_pending(old_attempt));
    let current_attempt = registry.reserve(peer, now)?;

    assert!(!registry.remove_pending(old_attempt));
    assert!(registry.contains(peer));
    assert!(registry.remove_pending(current_attempt));
    Ok(())
}

#[test]
fn test_connection_lifecycle_registry_expires_only_unopened_handshakes() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 8));
    let now = 1_000;
    let active_peer = SecretKey::random().address().into();
    let pending_peer = SecretKey::random().address().into();
    let active_attempt = registry.reserve(active_peer, now)?;
    assert!(registry.activate_for_test(active_attempt));
    let pending_attempt = registry.reserve(pending_peer, now)?;

    let expired = registry.expire(now + PENDING_CONNECTION_TIMEOUT_MS);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].attempt, pending_attempt);
    assert_eq!(expired[0].age_ms, PENDING_CONNECTION_TIMEOUT_MS);
    assert_eq!(expired[0].phase.as_str(), "pending");
    assert_eq!(registry.pending_len(), 0);
    assert_eq!(registry.active_attempt(active_peer), Some(active_attempt));
    Ok(())
}

#[test]
fn test_connection_lifecycle_registry_expires_abandoned_admission() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 8));
    let now = 1_000;
    let peer = SecretKey::random().address().into();
    let replacement_peer = SecretKey::random().address().into();
    let attempt = registry.reserve(peer, now)?;

    assert!(registry.begin_admission(attempt));
    assert_eq!(registry.admitting_attempt(peer), Some(attempt));
    assert_eq!(registry.pending_len(), 1);

    let expired = registry.expire(now + PENDING_CONNECTION_TIMEOUT_MS);

    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].attempt, attempt);
    assert_eq!(expired[0].age_ms, PENDING_CONNECTION_TIMEOUT_MS);
    assert_eq!(expired[0].phase.as_str(), "admitting");
    assert!(!registry.contains(peer));
    assert_eq!(registry.pending_len(), 0);
    assert!(registry.reserve(replacement_peer, now).is_ok());
    Ok(())
}

#[test]
fn test_promotion_replaces_pending_with_active_in_one_state_slot() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 8));
    let now = 1_000;
    let peer = SecretKey::random().address().into();
    let attempt = registry.reserve(peer, now)?;

    assert!(registry.activate_for_test(attempt));
    assert_eq!(registry.pending_len(), 0);
    assert_eq!(registry.pending_attempt(peer), None);
    assert_eq!(registry.active_attempt(peer), Some(attempt));
    assert!(matches!(
        registry.reserve(peer, now),
        Err(Error::AlreadyConnected)
    ));
    Ok(())
}

#[test]
fn test_terminal_send_marker_is_generation_scoped_and_survives_until_retirement() -> Result<()> {
    let mut registry = ConnectionLifecycleRegistry::new(LifecycleBounds::new(1, 8));
    let peer = SecretKey::random().address().into();
    let attempt = registry.reserve(peer, 1_000)?;
    assert!(registry.activate_for_test(attempt));

    assert!(registry.mark_send_terminal(attempt));
    assert_eq!(registry.active_attempt(peer), Some(attempt));
    assert_eq!(registry.sendable_attempt(peer), None);
    assert_eq!(registry.active_connections().attempt(peer), None);
    assert_eq!(registry.admitted_connections().attempt(peer), Some(attempt));
    assert!(registry.remove_active(attempt));

    let replacement = registry.reserve(peer, 2_000)?;
    assert!(registry.activate_for_test(replacement));
    assert_eq!(registry.sendable_attempt(peer), Some(replacement));
    assert!(!registry.mark_send_terminal(attempt));
    Ok(())
}

#[cfg(feature = "dummy")]
/// Prove a send-terminal generation cannot re-enter predecessor or finger topology.
///
/// Both topology entry points execute after terminal send evidence is recorded,
/// so neither notification nor a valid finger report may restore the peer.
#[tokio::test]
async fn test_terminal_send_generation_cannot_reenter_topology() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    let connection = transport
        .admitted_send_connection(peer)?
        .ok_or(Error::ConnectionNotFound)?;
    assert!(connection.mark_send_terminal()?);
    assert!(transport.is_send_terminal_attempt(attempt)?);

    assert_eq!(transport.notify_admitted_predecessor(peer)?, None);
    assert_ne!(*transport.dht.lock_predecessor()?, Some(peer));
    let request = finger_request(&transport, 0)?;
    assert_eq!(
        transport.record_finger_candidate(peer, request)?,
        FingerUpdateDisposition::Unroutable
    );
    assert_eq!(transport.dht.lock_finger()?.get(0), None);
    Ok(())
}

#[tokio::test]
async fn test_admitted_peer_cannot_be_replaced_by_a_pending_handshake() -> Result<()> {
    let transport = TransportSpec::default().build()?;
    let peer = SecretKey::random().address().into();
    let attempt = transport.reserve_pending_connection(peer).await?;

    assert!(transport.activate_connection_for_test(attempt)?);
    assert!(matches!(
        transport.reserve_pending_connection(peer).await,
        Err(Error::AlreadyConnected)
    ));
    Ok(())
}

#[tokio::test]
async fn test_pending_promotion_is_atomic_under_lifecycle_lock() -> Result<()> {
    let transport = default_transport()?;
    let peer = SecretKey::random().address().into();
    let attempt = transport.reserve_pending_connection(peer).await?;
    let promotion_entered = Arc::new(std::sync::Barrier::new(2));
    let release_promotion = Arc::new(std::sync::Barrier::new(2));
    let reservation_prepared = Arc::new(std::sync::Barrier::new(2));
    let release_reservation_commit = Arc::new(std::sync::Barrier::new(2));
    let (reservation_contended_tx, reservation_contended_rx) = std::sync::mpsc::sync_channel(0);
    let (reservation_done_tx, reservation_done_rx) = std::sync::mpsc::channel();
    let reservation_transport = Arc::clone(&transport);
    let reservation_prepared_thread = Arc::clone(&reservation_prepared);
    let release_reservation_commit_thread = Arc::clone(&release_reservation_commit);
    let reservation = std::thread::spawn(move || {
        let result = futures::executor::block_on(
            reservation_transport.reserve_pending_connection_with_observer_for_test(
                peer,
                || {
                    reservation_prepared_thread.wait();
                    release_reservation_commit_thread.wait();
                },
                || {
                    let _ = reservation_contended_tx.send(
                        reservation_transport
                            .connection_lifecycle
                            .is_held_for_test(),
                    );
                },
            ),
        );
        let _ = reservation_done_tx.send(());
        result
    });

    // The reservation has completed its asynchronous cleanup. Only then start promotion and
    // hold the shared boundary; releasing this barrier makes the reservation attempt its real
    // commit lock, rather than merely racing before cleanup.
    reservation_prepared.wait();
    let promotion_transport = Arc::clone(&transport);
    let promotion_entered_thread = Arc::clone(&promotion_entered);
    let release_promotion_thread = Arc::clone(&release_promotion);
    let promotion = std::thread::spawn(move || {
        promotion_transport.activate_connection_with_observer_for_test(attempt, |transport| {
            assert!(transport.connection_lifecycle.is_held_for_test());
            promotion_entered_thread.wait();
            release_promotion_thread.wait();
        })
    });
    promotion_entered.wait();
    release_reservation_commit.wait();
    assert!(reservation_contended_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .map_err(|error| Error::InvalidMessage(format!("reservation did not contend: {error}")))?);
    assert!(matches!(
        reservation_done_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    release_promotion.wait();
    assert!(promotion
        .join()
        .map_err(|_| Error::InvalidMessage("promotion thread panicked".to_string()))??);
    assert!(matches!(
        reservation
            .join()
            .map_err(|_| Error::InvalidMessage("reservation thread panicked".to_string()))?,
        Err(Error::AlreadyConnected)
    ));
    assert!(transport.is_active_connection_attempt(attempt));
    Ok(())
}

#[tokio::test]
async fn test_admitting_peer_remains_unroutable_until_commit() -> Result<()> {
    let transport = TransportSpec::default().build()?;
    let peer = SecretKey::random().address().into();
    let attempt = transport.reserve_pending_connection(peer).await?;
    let mut observed_transition = false;

    assert!(
        transport.begin_connection_admission_with_observer_for_test(attempt, |transport| {
            observed_transition = true;
            assert!(transport.connection_lifecycle.is_held_for_test());
            assert!(transport
                .is_admitting_connection_attempt(attempt)
                .expect("lifecycle registry must remain readable"));
            assert!(!transport.is_active_connection_attempt(attempt));
            assert!(!transport
                .dht
                .successors()
                .contains(&peer)
                .expect("successor state must remain readable"));
        },)?
    );

    assert!(observed_transition);
    assert!(transport.is_admitting_connection_attempt(attempt)?);
    assert!(transport.get_connection(peer).is_none());
    assert!(!transport.dht.successors().contains(&peer)?);
    assert_eq!(transport.pending_connection_count()?, 1);
    assert!(transport.cancel_unadmitted_connection(attempt).await?);
    assert_eq!(transport.pending_connection_count()?, 0);
    Ok(())
}

#[tokio::test]
async fn test_pending_offer_is_not_routable_or_visible_to_dht() -> Result<()> {
    let transport = default_transport()?;
    let peer = SecretKey::random().address().into();
    let callback = SwarmTransportCallback::new(Arc::clone(&transport));

    let _offer = transport
        .prepare_connection_offer_with_attempt(peer, callback)
        .await?;

    assert!(transport.get_connection(peer).is_none());
    assert_eq!(transport.pending_connection_count()?, 1);
    assert!(!transport.dht.successors().contains(&peer)?);

    transport.disconnect(peer).await?;
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_incoming_offer_replaces_an_unroutable_admitted_generation() -> Result<()> {
    let local = default_transport()?;
    let peer = default_transport()?;
    let peer_did = peer.dht.did;

    let old_callback = SwarmTransportCallback::new(Arc::clone(&local));
    let (old, _) = local
        .prepare_connection_offer_with_attempt(peer_did, old_callback)
        .await?;
    assert!(local.activate_connection_for_test(old)?);
    local.dht.admit_connected(peer_did, None)?;
    local.force_connection_state_without_callback(
        peer_did,
        TransportConnectionState::Disconnected,
    )?;
    local.force_peer_channel_open_without_callback(peer_did, Some(true))?;

    let offer_callback = SwarmTransportCallback::new(Arc::clone(&peer));
    let (_, offer) = peer
        .prepare_connection_offer_with_attempt(local.dht.did, offer_callback)
        .await?;
    let answer_callback = SwarmTransportCallback::new(Arc::clone(&local));

    local
        .answer_remote_connection(peer_did, answer_callback, &offer)
        .await?;

    let replacement = local
        .pending_attempt(peer_did)?
        .ok_or(Error::SwarmMissTransport(peer_did))?;
    assert_ne!(replacement, old);
    assert!(!local.is_active_connection_attempt(old));
    assert!(
        !local.dht.successors().contains(&peer_did)?,
        "the retired generation must leave topology before replacement admission"
    );

    assert!(local.cancel_unadmitted_connection(replacement).await?);
    peer.disconnect(local.dht.did).await?;
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_incoming_offer_replaces_an_orphaned_physical_connection() -> Result<()> {
    let local = default_transport()?;
    let peer = default_transport()?;
    let peer_did = peer.dht.did;

    let orphan_callback = SwarmTransportCallback::new(Arc::clone(&local));
    let (orphan, _) = local
        .prepare_connection_offer_with_attempt(peer_did, orphan_callback)
        .await?;
    assert!(local.retire_pending_connection(orphan)?);
    assert_eq!(
        local.raw_connection_owner(peer_did)?,
        RawConnectionOwner::Orphan
    );

    let offer_callback = SwarmTransportCallback::new(Arc::clone(&peer));
    let (_, offer) = peer
        .prepare_connection_offer_with_attempt(local.dht.did, offer_callback)
        .await?;
    let answer_callback = SwarmTransportCallback::new(Arc::clone(&local));
    local
        .answer_remote_connection(peer_did, answer_callback, &offer)
        .await?;

    let replacement = local
        .pending_attempt(peer_did)?
        .ok_or(Error::SwarmMissTransport(peer_did))?;
    assert_ne!(replacement, orphan);
    assert_eq!(
        local.raw_connection_owner(peer_did)?,
        RawConnectionOwner::Pending(replacement)
    );

    assert!(local.cancel_unadmitted_connection(replacement).await?);
    peer.disconnect(local.dht.did).await?;
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_physical_connection_creation_serializes_replaced_generations() -> Result<()> {
    let transport = default_transport()?;
    let peer = SecretKey::random().address().into();
    let creation = transport.connection_creation.lease(peer);
    let creation_guard = creation.acquire().await;

    let old = transport.reserve_pending_connection(peer).await?;
    let old_callback =
        SwarmTransportCallback::new(Arc::clone(&transport)).with_pending_connection_attempt(old);
    let old_creation = transport.new_pending_connection(old, old_callback);
    futures::pin_mut!(old_creation);
    assert!(futures::poll!(old_creation.as_mut()).is_pending());

    assert!(transport.retire_pending_connection(old)?);
    let replacement = transport.reserve_pending_connection(peer).await?;
    let replacement_callback = SwarmTransportCallback::new(Arc::clone(&transport))
        .with_pending_connection_attempt(replacement);
    let replacement_creation = transport.new_pending_connection(replacement, replacement_callback);
    futures::pin_mut!(replacement_creation);
    assert!(futures::poll!(replacement_creation.as_mut()).is_pending());

    drop(creation_guard);
    assert!(matches!(
        old_creation.await,
        Err(Error::ConnectionAttemptSuperseded {
            peer: observed,
            generation,
        }) if observed == peer && generation == old.generation()
    ));
    replacement_creation.await?;

    assert!(transport.is_pending_connection_attempt(replacement)?);
    assert!(transport.get_raw_connection(peer).is_some());
    assert!(transport.cancel_unadmitted_connection(replacement).await?);
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_final_send_admission_serializes_generation_route_and_readiness() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    transport.dht.admit_connected(peer, None)?;

    let admitted = transport
        .admitted_send_connection(peer)?
        .ok_or(Error::SwarmMissTransport(peer))?;
    let admission = admitted;
    let dht = Arc::clone(&transport.dht);
    let send_permit = SendPermit::always();
    let acceptance = send_permit.acceptance();
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let admission_thread = {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        std::thread::spawn(move || -> Result<bool> {
            let route_check = admission.with_current_connection(|connection| {
                dht.with_permitted_storage_sync_route(
                    StorageSyncDestination::PhysicalOwner(peer),
                    peer,
                    || {
                        entered.wait();
                        release.wait();
                        connection.readiness().can_make_progress()
                            && send_permit.try_mark_irrevocable().is_some()
                    },
                )
            })?;
            let Some(route_check) = route_check else {
                return Err(Error::ConnectionAttemptSuperseded {
                    peer,
                    generation: attempt.generation(),
                });
            };
            route_check?.ok_or_else(|| {
                Error::InvalidMessage("storage route was unexpectedly revoked".to_string())
            })
        })
    };
    entered.wait();

    let (retirement_started_tx, retirement_started_rx) = std::sync::mpsc::sync_channel(0);
    let (retirement_done_tx, retirement_done_rx) = std::sync::mpsc::channel();
    let retirement_transport = Arc::clone(&transport);
    let retirement_thread = std::thread::spawn(move || {
        let _ = retirement_started_tx.send(());
        let result = retirement_transport.retire_active_connection_for_test(attempt, |_| Ok(()));
        let _ = retirement_done_tx.send(());
        result
    });
    retirement_started_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .map_err(|error| Error::InvalidMessage(format!("retirement did not start: {error}")))?;

    let (topology_started_tx, topology_started_rx) = std::sync::mpsc::sync_channel(0);
    let (topology_done_tx, topology_done_rx) = std::sync::mpsc::channel();
    let topology_dht = Arc::clone(&transport.dht);
    let topology_thread = std::thread::spawn(move || {
        let _ = topology_started_tx.send(());
        let result = topology_dht.remove(peer);
        let _ = topology_done_tx.send(());
        result
    });
    topology_started_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .map_err(|error| {
            Error::InvalidMessage(format!("topology update did not start: {error}"))
        })?;

    assert!(retirement_done_rx
        .recv_timeout(std::time::Duration::from_millis(25))
        .is_err());
    assert!(topology_done_rx
        .recv_timeout(std::time::Duration::from_millis(25))
        .is_err());

    release.wait();
    assert!(admission_thread
        .join()
        .map_err(|_| Error::InvalidMessage("send admission thread panicked".to_string()))??);
    assert!(acceptance.is_irrevocable());
    assert_eq!(
        retirement_thread
            .join()
            .map_err(|_| Error::InvalidMessage("retirement thread panicked".to_string()))??,
        Some(())
    );
    topology_thread
        .join()
        .map_err(|_| Error::InvalidMessage("topology thread panicked".to_string()))??;

    assert!(!transport.has_active_connection(peer));
    assert!(!transport.dht.successors().contains(&peer)?);
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_stale_send_after_retirement_does_not_recreate_outbound_scheduler() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    let payload = MessagePayload::new_send(
        Message::custom(b"stale-after-admission")?,
        transport.message_signer(),
        peer,
        peer,
    )?;
    let retire_transport = Arc::clone(&transport);

    let outcome = transport
        .send_payload_detached_observing_scheduler_submit_for_test(payload, move || {
            assert!(matches!(
                retire_transport.retire_active_connection_for_test(attempt, |_| Ok(())),
                Ok(Some(()))
            ));
        })
        .await?;

    assert_eq!(outcome, SendCompletionOutcome::Cancelled);
    assert_eq!(transport.outbound_schedulers.peer_count_for_test(), 0);
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_routable_join_serializes_with_generation_retirement() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    let (hold_lifecycle, lifecycle_gate) = lifecycle_test_gate();
    let join_transport = Arc::clone(&transport);
    let join_thread = BoundedThread::spawn(move || {
        join_transport.join_routable_peer_with_observer_for_test(peer, hold_lifecycle)
    });
    lifecycle_gate.wait_until_entered()?;
    let retirement = BlockedRetirement::spawn(Arc::clone(&transport), peer, attempt);
    retirement.wait_until_registered(&transport)?;

    lifecycle_gate.release()?;
    assert!(join_thread.finish("routable join")??.is_some());
    assert_eq!(retirement.finish()?, Some(()));
    assert!(!transport.has_active_connection(peer));
    assert!(!transport.dht.successors().contains(&peer)?);
    Ok(())
}

#[cfg(feature = "dummy")]
/// Prove correlated topology stabilization serializes with generation retirement.
///
/// The test holds the lifecycle gate after report confirmation, queues
/// retirement behind it, and verifies retirement removes every committed peer
/// reference once the stabilization transition finishes.
#[tokio::test]
async fn test_topology_report_serializes_with_generation_retirement() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    transport.dht.admit_connected(peer, None)?;
    // Seed the same stabilization request id that the report below will spend.
    let request_id = uuid::Uuid::from_u128(1);
    let _ = transport.dht.begin_stabilization(request_id)?;
    // The claim must stay alive until the report is applied below: dropping
    // it would release the token and make the transition stale.
    let claim = transport.dht.claim_stabilization_report(peer, request_id)?;
    assert!(claim.is_some());
    let reported = TopoInfo {
        successors: vec![peer],
        predecessor: Some(peer),
        predecessors: vec![peer],
        relay_custody: crate::dht::RelayCustody::Holds,
    };
    let (hold_lifecycle, lifecycle_gate) = lifecycle_test_gate();
    let stabilization_transport = Arc::clone(&transport);
    let stabilization_thread = BoundedThread::spawn(move || {
        stabilization_transport.stabilize_routable_topology_with_observer_for_test(
            peer,
            request_id,
            &reported,
            hold_lifecycle,
        )
    });
    lifecycle_gate.wait_until_entered()?;
    let retirement = BlockedRetirement::spawn(Arc::clone(&transport), peer, attempt);
    retirement.wait_until_registered(&transport)?;

    lifecycle_gate.release()?;
    assert!(stabilization_thread.finish("topology report")??.is_some());
    assert_eq!(retirement.finish()?, Some(()));
    assert!(!transport.has_active_connection(peer));
    assert!(!transport.dht.successors().contains(&peer)?);
    assert_ne!(*transport.dht.lock_predecessor()?, Some(peer));
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_predecessor_notification_serializes_with_generation_retirement() -> Result<()> {
    let (transport, peer, attempt) = transport_with_routable_peer().await?;
    let (hold_lifecycle, lifecycle_gate) = lifecycle_test_gate();
    let notification_transport = Arc::clone(&transport);
    let notification_thread = BoundedThread::spawn(move || {
        notification_transport
            .notify_admitted_predecessor_with_observer_for_test(peer, hold_lifecycle)
    });
    lifecycle_gate.wait_until_entered()?;
    let retirement = BlockedRetirement::spawn(Arc::clone(&transport), peer, attempt);
    retirement.wait_until_registered(&transport)?;

    lifecycle_gate.release()?;
    assert_eq!(
        notification_thread.finish("predecessor notification")??,
        Some(peer)
    );
    assert_eq!(retirement.finish()?, Some(()));
    assert!(!transport.has_active_connection(peer));
    assert_ne!(*transport.dht.lock_predecessor()?, Some(peer));
    Ok(())
}

#[cfg(feature = "dummy")]
/// Prove that a stabilization report from an active routable head whose advertised peers are all
/// unroutable still commits the stabilization transition (emitting `Notify(reporter)`) and records
/// passive 1-hop bridge hints (`#1195`).
#[tokio::test]
async fn test_empty_confirmed_stabilization_report_commits_notify_and_records_bridged_peers(
) -> Result<()> {
    let (transport, reporter, _attempt) = transport_with_routable_peer().await?;
    transport.dht.admit_connected(reporter, None)?;
    let request_id = uuid::Uuid::from_u128(77);
    let _ = transport.dht.begin_stabilization(request_id)?;
    let claim = transport
        .dht
        .claim_stabilization_report(reporter, request_id)?;
    assert!(claim.is_some());

    let unreachable_succ = SecretKey::random().address().into();
    let unreachable_pred = SecretKey::random().address().into();
    let reported = TopoInfo {
        successors: vec![unreachable_succ],
        predecessor: Some(unreachable_pred),
        predecessors: vec![unreachable_pred],
        relay_custody: crate::dht::RelayCustody::Holds,
    };

    let committed = transport.stabilize_routable_topology(reporter, request_id, &reported)?;
    drop(claim);

    assert_eq!(
        committed,
        Some(crate::dht::PeerRingAction::MultiActions(vec![
            crate::dht::PeerRingAction::RemoteAction(
                reporter,
                crate::dht::PeerRingRemoteAction::Notify(transport.dht.did),
            ),
        ]))
    );
    let state = transport.dht.topology_state()?;
    assert_eq!(state.bridged.get(&unreachable_succ), Some(&reporter));
    assert_eq!(state.bridged.get(&unreachable_pred), Some(&reporter));
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_candidate_dial_backoff_records_failure_and_clears_on_reset() -> Result<()> {
    let (transport, _peer, _attempt) = transport_with_routable_peer().await?;
    let unreachable: Did = SecretKey::random().address().into();
    assert!(!transport.is_candidate_dial_backed_off(unreachable));

    transport.record_candidate_dial_failure(unreachable);
    assert!(transport.is_candidate_dial_backed_off(unreachable));

    transport.clear_candidate_dial_backoff(unreachable);
    assert!(!transport.is_candidate_dial_backed_off(unreachable));
    Ok(())
}

/// Candidate dial backoff (#1195, #1222) is recorded only for outbound (`Handshake::Offering`)
/// attempts that still own their pending slot: inbound `Handshake::Answering` failures/timeouts,
/// yielded offers, and local capacity refusals must not penalize the peer.
#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_candidate_dial_backoff_ignores_inbound_yielded_and_capacity_refusals() -> Result<()> {
    let transport = default_transport()?;
    let inbound_peer: Did = SecretKey::random().address().into();

    // 1. Inbound Answering failure via abandon_pending_connection does not record dial backoff.
    let answering = transport
        .reserve_pending_connection_for(
            inbound_peer,
            crate::swarm::transport::pending::Handshake::Answering {
                awaiting_step: None,
            },
        )
        .await?;
    transport
        .abandon_pending_connection(answering, "sending connection answer")
        .await;
    assert!(
        !transport.is_candidate_dial_backed_off(inbound_peer),
        "inbound answering failure must not record candidate dial backoff"
    );

    // 2. Inbound Answering timeout via expire_pending_connections does not record dial backoff.
    {
        let mut lifecycles = transport.peer_lifecycles()?;
        let expired_time = crate::utils::get_epoch_ms_i64()
            - crate::swarm::transport::pending::PENDING_CONNECTION_TIMEOUT_MS
            - 1;
        lifecycles.reserve_for(
            inbound_peer,
            expired_time,
            crate::swarm::transport::pending::Handshake::Answering {
                awaiting_step: None,
            },
        )?;
    }
    transport.expire_pending_connections().await?;
    assert!(
        !transport.is_candidate_dial_backed_off(inbound_peer),
        "inbound answering expiry must not record candidate dial backoff"
    );

    // 3. An outbound attempt that already yielded to a crossing offer does not record dial
    // backoff when its superseded task later calls abandon_pending_connection.
    let glare_peer: Did = SecretKey::random().address().into();
    let offering = transport
        .reserve_pending_connection_for(
            glare_peer,
            crate::swarm::transport::pending::Handshake::offering(
                crate::swarm::transport::pending::OfferOwner::Overlay,
            ),
        )
        .await?;
    let yielded_to = transport
        .yield_pending_in(
            offering,
            crate::swarm::transport::pending::Handshake::offering(
                crate::swarm::transport::pending::OfferOwner::Overlay,
            ),
        )
        .await?;
    assert!(yielded_to.is_some());
    transport
        .abandon_pending_connection(offering, "superseded offer step")
        .await;
    assert!(
        !transport.is_candidate_dial_backed_off(glare_peer),
        "superseded outbound attempt must not penalize peer that won glare"
    );
    if let Some(answering) = yielded_to {
        transport.cancel_unadmitted_connection(answering).await?;
    }

    // 4. Local pending capacity exhaustion does not record candidate dial backoff.
    let cap_transport = default_transport()?;
    {
        let mut lifecycles = cap_transport.peer_lifecycles()?;
        lifecycles
            .set_bounds_for_test(crate::swarm::transport::pending::LifecycleBounds::new(1, 2));
    }
    let holder: Did = SecretKey::random().address().into();
    let _held = cap_transport.reserve_pending_connection(holder).await?;
    let blocked_peer: Did = SecretKey::random().address().into();
    let blocked_cb = SwarmTransportCallback::new(Arc::clone(&cap_transport));
    let res = cap_transport.connect(blocked_peer, blocked_cb).await;
    assert!(matches!(
        res,
        Err(Error::PendingConnectionCapacityExceeded { capacity: 1 })
    ));
    assert!(
        !cap_transport.is_candidate_dial_backed_off(blocked_peer),
        "local pending capacity refusal must not record candidate dial backoff"
    );
    Ok(())
}

/// `SwarmTransport::set_delegatee_key` enforces delegator DID match, delegator signature
/// validity, and strictly monotone signing horizon (#1223).
#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_set_delegatee_key_enforces_signature_and_monotone_horizon() -> Result<()> {
    let key = SecretKey::random();
    let t0: u128 = 1_800_000_000_000;
    let ttl_ms: u64 = 600_000;
    let initial = crate::delegation::DelegateeKey::new_with_seckey_at(&key, ttl_ms, t0)?;
    let swarm = crate::swarm::SwarmBuilder::new(
        crate::tests::TEST_NETWORK_ID,
        crate::tests::test_transport(crate::tests::default::TEST_TRAVERSAL_SERVERS),
        Box::new(crate::storage::MemStorage::new()),
        initial.clone(),
    )
    .build();

    // Same horizon is refused.
    let same_horizon = crate::delegation::DelegateeKey::new_with_seckey_at(&key, ttl_ms, t0)?;
    assert!(matches!(
        swarm.set_delegatee_key(same_horizon),
        Err(Error::DelegationExpiresWithinMargin)
    ));
    assert_eq!(
        swarm.transport.delegatee_key().delegatee_public_key(),
        initial.delegatee_public_key()
    );

    // Earlier horizon is refused.
    let earlier_horizon =
        crate::delegation::DelegateeKey::new_with_seckey_at(&key, ttl_ms, t0 - 1_000)?;
    assert!(matches!(
        swarm.set_delegatee_key(earlier_horizon),
        Err(Error::DelegationExpiresWithinMargin)
    ));

    // Later horizon with tampered delegator signature is refused at deserialization (#1199),
    // and a valid delegation from a different delegator is refused by set_delegatee_key (#1223).
    let valid_next = crate::delegation::DelegateeKey::new_with_seckey_at(&key, ttl_ms, t0 + 1_000)?;
    let mut dumped: serde_json::Value =
        serde_json::to_value(&valid_next).map_err(|e| Error::InvalidMessage(e.to_string()))?;
    dumped["delegation"]["delegator_signature"] = serde_json::json!(vec![0u8; 65]);
    assert!(
        serde_json::from_value::<crate::delegation::DelegateeKey>(dumped).is_err(),
        "DelegateeKey deserialization must reject a tampered delegator signature"
    );
    let wrong_delegator = crate::delegation::DelegateeKey::new_with_seckey_at(
        &SecretKey::random(),
        ttl_ms,
        t0 + 1_000,
    )?;
    assert!(matches!(
        swarm.set_delegatee_key(wrong_delegator),
        Err(Error::Crypto(
            rings_crypto::error::CryptoError::VerifySignatureFailed
        ))
    ));
    assert_eq!(
        swarm.transport.delegatee_key().delegatee_public_key(),
        initial.delegatee_public_key()
    );

    // Valid key with strictly later horizon succeeds.
    let next_pubkey = valid_next.delegatee_public_key();
    swarm.set_delegatee_key(valid_next)?;
    assert_eq!(
        swarm.transport.delegatee_key().delegatee_public_key(),
        next_pubkey
    );
    Ok(())
}

#[cfg(feature = "dummy")]
#[tokio::test]
async fn test_bridged_destination_is_reachable_via_connected_bridge() -> Result<()> {
    let transport_only = default_transport()?;
    let did_c: Did = SecretKey::random().address().into();
    let did_d: Did = SecretKey::random().address().into();

    let handler_only = crate::message::MessageHandler::new(Arc::clone(&transport_only));
    assert!(matches!(
        handler_only.destination_reachability(did_d)?,
        crate::message::handlers::custom::Reachability::Offline
    ));

    let transport_a = default_transport()?;
    let _pending_c = transport_a.reserve_pending_connection(did_c).await?;
    let _ = transport_a.dht.admit_connected(did_c, None)?;
    let _ = crate::dht::types::Chord::notify(&*transport_a.dht, did_c)?;
    transport_a.dht.record_bridged_peers(did_c, vec![did_d])?;
    let handler_a = crate::message::MessageHandler::new(Arc::clone(&transport_a));
    assert!(matches!(
        handler_a.destination_reachability(did_d)?,
        crate::message::handlers::custom::Reachability::Reachable
    ));
    Ok(())
}

/// The detached boundary under worker loss: a `Cancelled` published after the claim.
#[cfg(feature = "dummy")]
mod detached;
#[cfg(feature = "dummy")]
/// Finger-specific transport lifecycle regression tests.
///
/// The child module checks that deferred proofs follow the exact connection
/// generation that owns admission, cancellation, or retirement.
mod finger;

#[cfg(feature = "dummy")]
/// Outbound scheduler shutdown regression tests.
///
/// The child module checks that a shutdown cancels exactly the sends that were not yet
/// irrevocable.
mod scheduler;

#[cfg(feature = "dummy")]
/// Probe-pass regression tests.
///
/// The child module checks that probe passes run one at a time, that a probe rides only
/// the connection of the generation it judges, and that only a direct answer takes the slot.
mod probe;
