//! Common A/C acceptance through public production APIs.
use listener::config::{check_channel, templates, DefaultConfig};
use listener::core::{ChannelName, ChannelState};
use listener::runtime::{Listener, OrchestratorError};

#[tokio::test]
async fn accepted_open_configuration_names_the_run_despite_a_later_edit() {
    let mut listener = Listener::with_default_capacities();
    let _events = listener.take_events();
    let mut accepted = templates::udp_template();
    accepted.name = ChannelName::new("Accepted");
    let id =
        listener.add_channel(check_channel(accepted.clone(), &DefaultConfig::default()).unwrap());
    let opened = listener.begin_start(id).unwrap().open().await;
    let mut edited = accepted;
    edited.name = ChannelName::new("Later edit");
    // A name change waits for a Stop (§6), so the later name is refused.
    assert!(matches!(
        listener.commit_config(
            id,
            check_channel(edited, &DefaultConfig::default()).unwrap(),
        ),
        Err(OrchestratorError::RenameUntilStopped(_))
    ));
    listener.finish_start(opened).unwrap();
    listener.stop(id).await.unwrap();
    assert_eq!(
        listener
            .snapshot(id)
            .await
            .unwrap()
            .last_run_summary
            .unwrap()
            .label,
        "Accepted"
    );
}

#[tokio::test(start_paused = true)]
async fn held_open_output_keeps_exclusion_until_it_is_disposed() {
    let mut listener = Listener::with_default_capacities();
    let _events = listener.take_events();
    let id = listener
        .add_channel(check_channel(templates::udp_template(), &DefaultConfig::default()).unwrap());
    let opened = listener.begin_start(id).unwrap().open().await;
    listener.stop(id).await.unwrap();
    assert_eq!(listener.state(id), Some(ChannelState::Stopped));
    assert!(
        listener.begin_start(id).is_err(),
        "the withdrawn output still owns its resource"
    );
    drop(opened);
    listener
        .start(id)
        .await
        .expect("disposal releases exclusion");
    listener.stop(id).await.unwrap();
    assert!(
        !listener.shutdown().await.is_complete(),
        "later recovery must retain the earlier incomplete Stop evidence"
    );
}
