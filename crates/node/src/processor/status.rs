//! Node inspection, peer measurement views, and bounded operator snapshots on [`Node`].

use std::num::NonZeroUsize;

use rings_core::dht::Did;
use rings_core::inspect::DHTInspect;
use rings_core::measure::PeerMeasurement;
use rings_core::measure::PeerMeasurementPage;
use rings_core::measure::PeerQuality;
use rings_core::message::OriginQuotaCounters;
use rings_rpc::protos::rings_node::NodeInfoResponse;

use super::local_rpc::SigningHorizonSnapshot;
use super::Node;
use crate::error::Error;
use crate::error::Result;
use crate::observability::HealthSnapshot;
use crate::observability::MailboxSnapshot;
use crate::observability::OperatorSnapshot;
use crate::observability::PeerRatingSnapshot;
use crate::observability::SessionKeySnapshot;
use crate::observability::OPERATOR_SCHEMA_VERSION;
use crate::observability::PEER_RATING_CAPACITY;

/// Stable text form of one advisory local peer-quality class.
const fn peer_quality_name(quality: PeerQuality) -> &'static str {
    match quality {
        PeerQuality::Healthy => "healthy",
        PeerQuality::Unknown => "unknown",
        PeerQuality::Degraded => "degraded",
    }
}

impl Node {
    /// Return local measurement counters for a peer, if observed.
    pub async fn peer_measurement(&self, did: Did) -> Option<PeerMeasurement> {
        self.swarm.peer_measurement(did).await
    }

    /// Return every retained local peer measurement.
    pub async fn peer_measurements(&self) -> Vec<PeerMeasurement> {
        let mut measurements = self.swarm.peer_measurements().await;
        measurements.sort_by_key(|measurement| measurement.did);
        measurements
    }

    /// Return one bounded page of retained local peer measurements.
    pub async fn peer_measurements_page(
        &self,
        after: Option<Did>,
        limit: NonZeroUsize,
    ) -> PeerMeasurementPage {
        self.swarm.peer_measurements_page(after, limit).await
    }

    /// Return aggregate final-destination origin-quota drops by lane and reason.
    pub fn origin_quota_counters(&self) -> OriginQuotaCounters {
        self.swarm.origin_quota_counters()
    }

    /// Builds a JSON/JS-safe snapshot of this node's active delegation signing horizon.
    pub(crate) fn signing_horizon_snapshot(&self) -> SigningHorizonSnapshot {
        let now_ms = self.clock().now_ms();
        let horizon = self.signing_horizon();
        SigningHorizonSnapshot {
            expires_at_ms: horizon.expires_at_ms().to_string(),
            horizon_ms: horizon.horizon_ms().to_string(),
            remaining_ms: horizon.horizon_ms().saturating_sub(now_ms).to_string(),
            signs_now: horizon.signs_at(now_ms),
        }
    }

    /// Inspect full node build version and swarm topology state.
    pub async fn get_node_info(&self) -> Result<NodeInfoResponse> {
        Ok(NodeInfoResponse {
            version: crate::util::build_version(),
            swarm: Some(crate::rpc_dto::swarm_info(self.swarm.inspect().await)),
        })
    }

    /// Assemble the documented v1 operator snapshot without serializing stored entry payloads.
    pub async fn operator_snapshot(&self) -> Result<OperatorSnapshot> {
        let generated_at_ms = self.clock().now_ms();
        let runtime = self.observability.runtime_snapshot(generated_at_ms);
        let delegation = self.delegatee_key().delegation();
        let expires_at_ms = delegation.expires_at_ms();
        let (rotation_succeeded_total, rotation_failed_total) = self.session_keys.rotation_counts();
        let mailbox = self
            .swarm
            .mailbox_storage_inspect()
            .await
            .map_err(Error::InternalError)?;
        let admitted_peer_count = u64::try_from(self.swarm.peers().len()).unwrap_or(u64::MAX);
        let has_admitted_peer = admitted_peer_count > 0;
        let dht = DHTInspect::inspect(&self.swarm.dht());
        let has_successor = !dht.successors.is_empty();
        let has_predecessor = dht.predecessor.is_some();
        let mut peer_ratings = self.peer_measurements().await;
        peer_ratings.sort_unstable_by_key(|measurement| measurement.did);
        peer_ratings.truncate(PEER_RATING_CAPACITY);
        let peer_ratings = peer_ratings
            .into_iter()
            .map(|measurement| PeerRatingSnapshot {
                peer: measurement.did.to_string(),
                reliability: peer_quality_name(measurement.quality),
                credit_score: measurement.credit_score.as_f64(),
                sent: measurement.evidence.sent,
                failed_to_send: measurement.evidence.failed_to_send,
                received: measurement.evidence.received,
                failed_to_receive: measurement.evidence.failed_to_receive,
            })
            .collect();

        Ok(OperatorSnapshot {
            schema_version: OPERATOR_SCHEMA_VERSION,
            generated_at_ms,
            process_started_at_ms: self.observability.process_started_at_ms(),
            counter_scope: "node_local_process_lifetime",
            messages: runtime.messages,
            recent_messages: runtime.recent_messages,
            session_key: SessionKeySnapshot {
                valid: !delegation.is_expired_at(generated_at_ms),
                created_at_ms: delegation.created_at_ms(),
                expires_at_ms,
                remaining_ms: expires_at_ms.saturating_sub(generated_at_ms),
                rotation_succeeded_total,
                rotation_failed_total,
                runtime_rotation_supported: true,
            },
            mailboxes: MailboxSnapshot {
                registered: mailbox.registered,
                held_messages: mailbox.held_messages,
                stored_total: runtime.messages.stored,
            },
            dht_lookups: runtime.dht_lookups,
            peer_ratings,
            health: HealthSnapshot {
                process_api_healthy: true,
                admitted_peer_count,
                has_admitted_peer,
                has_successor,
                has_predecessor,
                overlay_ready: has_admitted_peer
                    && has_successor
                    && self.signing_horizon().signs_at(generated_at_ms),
            },
        })
    }
}
