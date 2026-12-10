//! Common A/C acceptance: callers observe Stop; they do not own its work.
use listener::config::{check_channel, templates, DefaultConfig};
use listener::core::ChannelState;
use listener::runtime::Listener;
use std::time::{Duration, Instant};

#[test]
fn stop_without_a_runtime_refuses_without_mutating_the_running_channel() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut listener = Listener::with_default_capacities();
    let _events = listener.take_events();
    let id = listener
        .add_channel(check_channel(templates::udp_template(), &DefaultConfig::default()).unwrap());
    runtime.block_on(listener.start(id)).unwrap();
    assert!(listener.begin_stop(id).is_err());
    assert_eq!(listener.state(id), Some(ChannelState::Running));
    runtime.block_on(listener.stop(id)).unwrap();
}

#[tokio::test]
async fn dropping_stop_observer_still_completes_a_clean_drain() {
    let mut listener = Listener::with_default_capacities();
    let _events = listener.take_events();
    let id = listener
        .add_channel(check_channel(templates::udp_template(), &DefaultConfig::default()).unwrap());
    listener.start(id).await.unwrap();
    drop(listener.begin_stop(id).unwrap());

    // This is the ordinary GUI/CLI tick, not shutdown or a manual finish_stop.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            listener.reconnects_due(Instant::now(), |_| false);
            if listener.state(id) == Some(ChannelState::Stopped) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("dropping the observer stranded a Stop");
    let snapshot = listener.snapshot(id).await.unwrap();
    assert!(snapshot.last_run_summary.unwrap().finalization_complete);
    listener
        .start(id)
        .await
        .expect("a clean drain permits restart");
    listener.stop(id).await.unwrap();
}

#[tokio::test]
async fn dropping_drained_result_does_not_lose_coordinator_outcome() {
    let mut listener = Listener::with_default_capacities();
    let _events = listener.take_events();
    let id = listener
        .add_channel(check_channel(templates::udp_template(), &DefaultConfig::default()).unwrap());
    listener.start(id).await.unwrap();
    let _ = listener.begin_stop(id).unwrap().drain().await;
    listener.reconnects_due(Instant::now(), |_| false);
    assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    assert!(
        listener
            .snapshot(id)
            .await
            .unwrap()
            .last_run_summary
            .unwrap()
            .finalization_complete
    );
    assert!(listener.shutdown().await.is_complete());
}
