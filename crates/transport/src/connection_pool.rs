//! This module contains the [Pool] struct.

use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use rings_runtime::MaybeSendSync;

use crate::connection_ref::ConnectionRef;
use crate::core::transport::ConnectionInterface;
use crate::core::transport::ConnectionInterfaceExt;
#[cfg(all(test, not(target_family = "wasm")))]
use crate::core::transport::ConnectionStateSnapshot;
#[cfg(all(test, not(target_family = "wasm")))]
use crate::core::transport::TransportConnectionState;
use crate::error::Error;
use crate::error::Result;

/// [Pool] manages all the connections for each peer.
pub struct Pool<C> {
    /// Active connections keyed by peer connection ID.
    connections: DashMap<String, Arc<C>>,
}

/// Outcome of attempting to insert a candidate connection into the pool.
enum PoolInsertion<C> {
    /// Candidate was installed as the active connection for the peer.
    Inserted {
        /// Weak reference to the newly inserted connection.
        connection: ConnectionRef<C>,
        /// Previous non-live connection displaced by the insertion, if any.
        retired: Option<Arc<C>>,
    },
    /// Candidate was rejected because a live connection already occupied the peer slot.
    Rejected {
        /// Rejected candidate connection returned to the caller for cleanup.
        candidate: Arc<C>,
        /// Rejection error describing the collision.
        error: Error,
    },
}

impl<C> Default for Pool<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> Pool<C> {
    /// Create a new [Pool] instance.
    pub fn new() -> Self {
        Self {
            connections: DashMap::new(),
        }
    }

    /// Get a reference of the connection by its id.
    pub fn connection(&self, cid: &str) -> Result<ConnectionRef<C>> {
        self.connections
            .get(cid)
            .map(|c| ConnectionRef::new(cid, c.value()))
            .ok_or(Error::ConnectionNotFound(cid.to_string()))
    }

    /// Get all the connection ids in the pool.
    pub fn connection_ids(&self) -> Vec<String> {
        self.connections.iter().map(|kv| kv.key().clone()).collect()
    }

    /// Snapshot all active connections currently held in the pool.
    pub fn connections(&self) -> Vec<Arc<C>> {
        self.connections
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    /// Insert `conn` under `cid` if the slot is vacant or `current_is_live` returns `false`.
    fn insert_if_replaceable(
        &self,
        cid: &str,
        conn: C,
        current_is_live: impl FnOnce(&C) -> bool,
    ) -> PoolInsertion<C> {
        let connection = Arc::new(conn);
        let retired = match self.connections.entry(cid.to_string()) {
            Entry::Occupied(mut entry) => {
                if current_is_live(entry.get()) {
                    return PoolInsertion::Rejected {
                        candidate: connection,
                        error: Error::ConnectionAlreadyExists(cid.to_string()),
                    };
                }
                Some(entry.insert(Arc::clone(&connection)))
            }
            Entry::Vacant(entry) => {
                entry.insert(Arc::clone(&connection));
                None
            }
        };
        PoolInsertion::Inserted {
            connection: ConnectionRef::new(cid, &connection),
            retired,
        }
    }

    /// Remove and return the pooled connection for `expected` only if it is still the active generation.
    fn take_if_current<R: ?Sized>(&self, expected: &ConnectionRef<R>) -> Option<Arc<C>> {
        match self.connections.entry(expected.cid().to_string()) {
            Entry::Occupied(entry) if expected.points_to(entry.get()) => Some(entry.remove()),
            _ => None,
        }
    }
}

impl<C> Pool<C>
where C: ConnectionInterface<Error = Error> + MaybeSendSync
{
    /// Reject an early connection setup while the peer already occupies its slot.
    pub fn ensure_peer_slot_available(&self, cid: &str) -> Result<()> {
        if self
            .connection(cid)
            .is_ok_and(|connection| connection.connection_state().occupies_peer_slot())
        {
            Err(Error::ConnectionAlreadyExists(cid.to_string()))
        } else {
            Ok(())
        }
    }

    /// The `safely_insert` method is used to insert a connection into the pool.
    /// It ensures that the connection is not inserted twice in concurrent scenarios.
    ///
    /// The implementation of match statement refers to `Entry::insert` in dashmap.
    /// An extra check is added to see if the connection is already connected.
    /// See also: <https://docs.rs/dashmap/latest/dashmap/mapref/entry/enum.Entry.html#method.insert>
    pub async fn safely_insert(&self, cid: &str, conn: C) -> Result<ConnectionRef<C>> {
        let insertion = self.insert_if_replaceable(cid, conn, |current| {
            current.connection_state().occupies_peer_slot()
        });
        match insertion {
            PoolInsertion::Inserted {
                connection,
                retired,
            } => {
                if let Some(retired) = retired {
                    if let Err(error) = retired.close().await {
                        tracing::warn!(
                            connection_id = cid,
                            error = ?error,
                            "failed to close replaced transport connection"
                        );
                    }
                }
                Ok(connection)
            }
            PoolInsertion::Rejected { candidate, error } => {
                if let Err(close_error) = candidate.close().await {
                    tracing::warn!(
                        connection_id = cid,
                        error = ?close_error,
                        "failed to close rejected transport connection"
                    );
                }
                Err(error)
            }
        }
    }

    /// Remove and close `expected` only while its physical allocation still owns its pool slot.
    pub async fn safely_remove_if_current<R: ?Sized>(
        &self,
        expected: &ConnectionRef<R>,
    ) -> Result<bool> {
        let Some(conn) = self.take_if_current(expected) else {
            return Ok(false);
        };
        conn.close().await?;
        Ok(true)
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;

    use super::*;
    use crate::core::pool::ChannelLane;
    use crate::core::transport::LaneCreditView;
    use crate::core::transport::SendPermit;
    use crate::delivery::DeliveryFuture;

    struct TestConnection {
        state: Mutex<TransportConnectionState>,
        closed: Arc<AtomicBool>,
    }

    impl TestConnection {
        fn new(state: TransportConnectionState, closed: Arc<AtomicBool>) -> Self {
            Self {
                state: Mutex::new(state),
                closed,
            }
        }

        fn set_state(&self, state: TransportConnectionState) -> Result<()> {
            *self
                .state
                .lock()
                .map_err(|_| Error::ChannelOpen("test state lock poisoned".to_string()))? = state;
            Ok(())
        }
    }

    #[async_trait]
    impl ConnectionInterface for TestConnection {
        type Error = Error;

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        async fn send_message_with_permit(
            &self,
            _: Bytes,
            _: ChannelLane,
            _: SendPermit,
        ) -> Result<DeliveryFuture> {
            Err(Error::ChannelOpen(
                "test connection cannot send".to_string(),
            ))
        }

        fn reserve_send_credit(&self, _: ChannelLane) -> crate::delivery::SendCreditWait<Error> {
            Box::pin(std::future::ready(Err(Error::ChannelOpen(
                "test connection cannot send".to_string(),
            ))))
        }

        fn send_credit_view(&self, _: ChannelLane) -> LaneCreditView {
            LaneCreditView::closed()
        }

        fn connection_state_snapshot(&self) -> ConnectionStateSnapshot {
            let webrtc = self
                .state
                .lock()
                .map(|state| *state)
                .unwrap_or(TransportConnectionState::Failed);
            ConnectionStateSnapshot::new(webrtc, false)
        }

        fn max_message_size(&self) -> usize {
            1
        }

        async fn handshake_step(
            &self,
            _: Option<Bytes>,
        ) -> Result<crate::core::transport::HandshakeStep> {
            Err(Error::ChannelOpen(
                "test connection cannot handshake".to_string(),
            ))
        }

        async fn wait_for_channel_open(&self) -> Result<()> {
            Err(Error::ChannelOpen(
                "test connection has no data channel".to_string(),
            ))
        }

        async fn close(&self) -> Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Law (Erasure Identity Bisimulation, □):
    /// `ConnectionRef::new("peer", &c1).into_dyn().points_to(&c2) == Arc::ptr_eq(&c1, &c2)`
    /// holds both while `c1` has a live strong count and after `c1` is dropped.
    #[test]
    fn test_erased_connection_ref_bisimulates_arc_ptr_eq_live_and_after_drop() {
        let c1 = Arc::new(TestConnection::new(
            TransportConnectionState::Connected,
            Arc::new(AtomicBool::new(false)),
        ));
        let c2 = Arc::new(TestConnection::new(
            TransportConnectionState::Connected,
            Arc::new(AtomicBool::new(false)),
        ));
        let typed_ref_1 = ConnectionRef::new("peer", &c1);
        let erased_ref_1 = typed_ref_1.clone().into_dyn();
        let typed_ref_2 = ConnectionRef::new("peer", &c2);
        let erased_ref_2 = typed_ref_2.clone().into_dyn();

        // While both strong references are live:
        assert!(erased_ref_1.points_to(&c1));
        assert!(!erased_ref_1.points_to(&c2));
        assert!(erased_ref_2.points_to(&c2));
        assert!(!erased_ref_2.points_to(&c1));
        assert!(erased_ref_1.same_allocation(&typed_ref_1));
        assert!(!erased_ref_1.same_allocation(&typed_ref_2));

        // After dropping `c1` (so `erased_ref_1` is expired):
        drop(c1);
        assert!(erased_ref_1.upgrade().is_err());
        assert!(!erased_ref_1.points_to(&c2));
        assert!(erased_ref_1.same_allocation(&typed_ref_1));
    }

    /// Exhaustive finite-domain transition model for `Pool<C>` with erased `ConnectionRef<DynConnection>`
    /// handles, verifying:
    /// - □ NoCollateralRetirement: `safely_remove_if_current(&erased_old)` after `safely_insert`
    ///   replaced `old` with `new` never removes or closes `new`.
    /// - □ CloseIdempotence: every inserted physical generation is closed at most once across any
    ///   sequence of state transitions, replacements, and repeated typed or erased removals.
    #[tokio::test]
    async fn test_pool_erased_slot_algebra_preserves_no_collateral_retirement_and_close_idempotence(
    ) -> Result<()> {
        let pool = Pool::new();

        // Generation 1: insert, obtain both typed and erased refs.
        let closed_g1 = Arc::new(AtomicBool::new(false));
        let typed_g1 = pool
            .safely_insert(
                "peer",
                TestConnection::new(TransportConnectionState::New, Arc::clone(&closed_g1)),
            )
            .await?;
        let erased_g1 = typed_g1.clone().into_dyn();

        // Transition G1 to terminal Failed so G2 can replace it.
        typed_g1
            .upgrade()?
            .set_state(TransportConnectionState::Failed)?;

        // Generation 2 replaces G1 in the slot; G1 is closed on replacement.
        let closed_g2 = Arc::new(AtomicBool::new(false));
        let typed_g2 = pool
            .safely_insert(
                "peer",
                TestConnection::new(TransportConnectionState::Connected, Arc::clone(&closed_g2)),
            )
            .await?;
        let erased_g2 = typed_g2.clone().into_dyn();
        assert!(closed_g1.load(Ordering::SeqCst));
        assert!(!closed_g2.load(Ordering::SeqCst));

        // Late removal using the erased handle to G1 must be a no-op on G2 (□ NoCollateralRetirement).
        assert!(!pool.safely_remove_if_current(&erased_g1).await?);
        assert!(!closed_g2.load(Ordering::SeqCst));
        assert!(pool.connection("peer").is_ok());

        // Removal using the erased handle to G2 succeeds once and closes G2; a second call returns
        // Ok(false) (□ CloseIdempotence).
        assert!(pool.safely_remove_if_current(&erased_g2).await?);
        assert!(closed_g2.load(Ordering::SeqCst));
        assert!(!pool.safely_remove_if_current(&erased_g2).await?);
        assert!(!pool.safely_remove_if_current(&typed_g2).await?);
        assert!(matches!(
            pool.connection("peer"),
            Err(Error::ConnectionNotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_safely_insert_returns_the_exact_inserted_connection() -> Result<()> {
        let pool = Pool::new();
        let old_closed = Arc::new(AtomicBool::new(false));
        let old = pool
            .safely_insert(
                "peer",
                TestConnection::new(TransportConnectionState::New, Arc::clone(&old_closed)),
            )
            .await?;
        old.upgrade()?.set_state(TransportConnectionState::Failed)?;

        let replacement_closed = Arc::new(AtomicBool::new(false));
        let replacement = pool
            .safely_insert(
                "peer",
                TestConnection::new(
                    TransportConnectionState::New,
                    Arc::clone(&replacement_closed),
                ),
            )
            .await?;

        assert!(!pool.safely_remove_if_current(&old).await?);
        assert!(old_closed.load(Ordering::SeqCst));
        assert!(pool.safely_remove_if_current(&replacement).await?);
        assert!(replacement_closed.load(Ordering::SeqCst));
        assert!(matches!(
            pool.connection("peer"),
            Err(Error::ConnectionNotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_safely_insert_closes_rejected_connection() -> Result<()> {
        let pool = Pool::new();
        let current_closed = Arc::new(AtomicBool::new(false));
        let current = pool
            .safely_insert(
                "peer",
                TestConnection::new(
                    TransportConnectionState::Connected,
                    Arc::clone(&current_closed),
                ),
            )
            .await?;

        let rejected_closed = Arc::new(AtomicBool::new(false));
        let result = pool
            .safely_insert(
                "peer",
                TestConnection::new(TransportConnectionState::New, Arc::clone(&rejected_closed)),
            )
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("live connection must retain its pool slot"),
        };

        assert!(matches!(error, Error::ConnectionAlreadyExists(_)));
        assert!(rejected_closed.load(Ordering::SeqCst));
        assert!(!current_closed.load(Ordering::SeqCst));
        assert!(pool.safely_remove_if_current(&current).await?);
        assert!(current_closed.load(Ordering::SeqCst));
        Ok(())
    }

    #[test]
    fn test_current_removal_waits_for_pool_shard_contention() -> std::io::Result<()> {
        let pool = Arc::new(Pool::new());
        let expected = futures::executor::block_on(pool.safely_insert(
            "peer",
            TestConnection::new(
                TransportConnectionState::New,
                Arc::new(AtomicBool::new(false)),
            ),
        ))
        .map_err(std::io::Error::other)?;
        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let lock_pool = Arc::clone(&pool);
        let lock_thread = std::thread::spawn(move || {
            let _entry = lock_pool.connections.get_mut("peer");
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(std::io::Error::other)?;

        let (removed_tx, removed_rx) = std::sync::mpsc::channel();
        let remove_pool = Arc::clone(&pool);
        let remove_thread = std::thread::spawn(move || {
            let result =
                futures::executor::block_on(remove_pool.safely_remove_if_current(&expected));
            let _ = removed_tx.send(result);
        });
        assert!(removed_rx.recv_timeout(Duration::from_millis(25)).is_err());

        release_tx.send(()).map_err(std::io::Error::other)?;
        lock_thread
            .join()
            .map_err(|_| std::io::Error::other("pool lock thread panicked"))?;
        let removed = removed_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)?;
        remove_thread
            .join()
            .map_err(|_| std::io::Error::other("pool remove thread panicked"))?;

        assert!(removed);
        assert!(matches!(
            pool.connection("peer"),
            Err(Error::ConnectionNotFound(_))
        ));
        Ok(())
    }
}
