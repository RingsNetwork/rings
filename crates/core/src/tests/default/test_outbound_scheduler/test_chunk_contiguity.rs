//! Chunked transfers of one class stay contiguous on the wire.

use rings_transport::connections::dummy_controlled;
use tokio::time::timeout;
use tokio::time::Duration;

use super::await_send;
use super::connected_nodes;
use super::invalid_test_state;
use super::wait_until;
use crate::error::Result;
use crate::message::Message;
use crate::swarm::application::ApplicationData;
use crate::swarm::transport::emitted_fragments_len_for_test;
use crate::swarm::transport::emitted_fragments_since_for_test;
use crate::swarm::transport::outbound_submit_count_for_test;
use crate::swarm::transport::reset_outbound_submit_count_for_test;
use crate::tests::default::dummy_hooks::MaxMessageSizeGuard;
use crate::tests::default::dummy_hooks::PausedDeliveryGuard;

fn assert_transfer_positions(chunks: &[[u32; 2]]) {
    let total = u32::try_from(chunks.len()).expect("chunk count fits u32");
    assert!(chunks.iter().enumerate().all(|(position, pair)| {
        let position = u32::try_from(position).expect("position fits u32");
        *pair == [position, total]
    }));
}

#[tokio::test]
async fn test_same_class_chunked_transfers_are_contiguous_on_the_wire() -> Result<()> {
    let (node1, node2) = connected_nodes().await?;
    let peer = node2.did();
    let _max_size = MaxMessageSizeGuard::new(8192);
    let _paused_delivery = PausedDeliveryGuard::new();
    let trace_before = emitted_fragments_len_for_test();

    node1
        .swarm
        .send_direct_message(ApplicationData::custom(&vec![0x11; 50_000]), peer)
        .await?;
    wait_until("first chunk delivery gate", || {
        dummy_controlled::delivery_future_waiting()
    })
    .await?;
    let initial = emitted_fragments_since_for_test(trace_before)
        .into_iter()
        .filter(|(target, _, _)| *target == peer)
        .collect::<Vec<_>>();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].2[0], 0);

    reset_outbound_submit_count_for_test();
    let second_swarm = node1.swarm.clone();
    let second_send = tokio::spawn(async move {
        second_swarm
            .send_direct_message(ApplicationData::custom(&vec![0x22; 40_000]), peer)
            .await
    });
    wait_until("second application transfer submission", || {
        outbound_submit_count_for_test() >= 1
    })
    .await?;
    dummy_controlled::release_delivery_future_gate();

    let mut bodies = Vec::new();
    timeout(Duration::from_secs(5), async {
        while bodies.len() < 2 {
            let payload = node2
                .listen_once()
                .await
                .ok_or_else(|| invalid_test_state("message stream closed while receiving"))?;
            if let Message::App(custom) = payload.transaction.data::<Message>()? {
                bodies.push(custom.payload.to_vec());
            }
        }
        Ok::<_, crate::error::Error>(())
    })
    .await
    .map_err(|_| invalid_test_state("timed out receiving complete chunk transfers"))??;
    await_send(second_send, "second application transfer").await?;
    assert_eq!(bodies, vec![vec![0x11; 50_000], vec![0x22; 40_000]]);

    let trace = emitted_fragments_since_for_test(trace_before)
        .into_iter()
        .filter(|(target, _, _)| *target == peer)
        .map(|(_, id, pair)| (id, pair))
        .collect::<Vec<_>>();
    let first_id = trace
        .first()
        .map(|(id, _)| *id)
        .ok_or_else(|| invalid_test_state("chunk trace was empty"))?;
    let second_id = trace
        .iter()
        .find(|(id, _)| *id != first_id)
        .map(|(id, _)| *id)
        .ok_or_else(|| invalid_test_state("second chunk transfer was not observed"))?;
    let first_chunks: Vec<_> = trace
        .iter()
        .filter(|(id, _)| *id == first_id)
        .map(|(_, pair)| *pair)
        .collect();
    let second_chunks: Vec<_> = trace
        .iter()
        .filter(|(id, _)| *id == second_id)
        .map(|(_, pair)| *pair)
        .collect();

    assert_transfer_positions(&first_chunks);
    assert_transfer_positions(&second_chunks);
    assert!(trace
        .iter()
        .take(first_chunks.len())
        .all(|(id, _)| *id == first_id));
    assert!(trace
        .iter()
        .skip(first_chunks.len())
        .all(|(id, _)| *id == second_id));
    Ok(())
}
